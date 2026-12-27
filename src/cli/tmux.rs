//! `orbix tmux <args>`: a tmux-compatible command surface over the socket API,
//! so tools and agents written for tmux drive Orbix panes. The mapping is
//! session → workspace, window → tab, pane → pane. Targets, output formats,
//! and the command subset follow tmux; anything outside the subset is refused
//! with `orbix tmux shim: unsupported …` instead of being ignored.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::api::schema::{
    EmptyParams, Method, PaneInfo, PaneLayoutParams, PaneListParams, PaneProcessInfoParams,
    PaneReadParams, PaneSendInputParams, PaneSendKeysParams, PaneSendTextParams, PaneSplitParams,
    PaneTarget, ReadFormat, ReadIntent, ReadSource, Request, SplitDirection, TabCreateParams,
    TabInfo, TabListParams, TabRenameParams, TabTarget, WorkspaceCreateParams, WorkspaceInfo,
};
use crate::workspace::{decode_public_number, public_workspace_number};

/// `%N` pane ids encode the Orbix pane id: `w{ws}:p{pane}` is `%{ws * PANE_ID_STRIDE + pane}`,
/// with `ws` and `pane` the public numbers those ids carry (the bijective alphabet of
/// `encode_public_number`: `1`-`9`, then `A`, `B`, …). The numbers never change while the
/// workspace and pane exist, so a `%N` keeps naming the same pane when workspaces are
/// reordered or others are closed. Panes of one workspace must number less than the stride
/// for two panes never to share an id.
const PANE_ID_STRIDE: u64 = 100_000;
const LIST_PANES_FORMAT: &str =
    "#{pane_index}: #{pane_title} (#{pane_width}x#{pane_height}) [#{pane_current_command}]";
const LIST_WINDOWS_FORMAT: &str = "#{window_index}: #{window_name} (#{window_panes} panes)";
const LIST_SESSIONS_FORMAT: &str = "#{session_name}: #{session_windows} windows";
const DISPLAY_FORMAT: &str = "#{session_name}:#{window_index}.#{pane_index}";
/// Everything a command may print before a trailing newline; `tmux -V` names the shim.
const VERSION_PREFIX: &str = "tmux (orbix shim ";

type Result<T, E = TmuxError> = std::result::Result<T, E>;

pub(super) fn run_tmux_command(args: &[String]) -> std::io::Result<i32> {
    let output = match Command::parse(args).and_then(|command| match command.offline()? {
        Some(output) => Ok(output),
        None => Session::connect().and_then(|session| command.run(&session)),
    }) {
        Ok(output) => output,
        Err(error) => return report(error),
    };
    crate::platform::begin_cli_output();
    print!("{output}");
    Ok(0)
}

fn report(error: TmuxError) -> std::io::Result<i32> {
    match error {
        TmuxError::Unsupported(what) => eprintln!("orbix tmux shim: unsupported {what}"),
        TmuxError::CantFind(kind, target) => eprintln!("can't find {kind}: {target}"),
        TmuxError::Duplicate(kind, name) => eprintln!("duplicate {kind}: {name}"),
        TmuxError::Api(response) => {
            eprintln!("{}", serde_json::to_string(&response).unwrap_or_default());
        }
        TmuxError::Io(error) => return Err(error),
        TmuxError::Unexpected(what) => eprintln!("orbix tmux shim: {what}"),
    }
    Ok(1)
}

#[derive(Debug)]
enum TmuxError {
    /// Outside the subset; the text names what.
    Unsupported(String),
    /// tmux's own wording for a target that names nothing.
    CantFind(&'static str, String),
    /// tmux's own wording for a name that is taken: `duplicate session: NAME`.
    Duplicate(&'static str, String),
    /// The server's error envelope, printed as every CLI command prints it.
    Api(Value),
    Io(std::io::Error),
    Unexpected(String),
}

impl From<std::io::Error> for TmuxError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

/// One tmux command with its own arguments.
struct Command {
    name: &'static str,
    args: Vec<String>,
}

/// Every command the shim answers, with the line `orbix --help` and completions show.
const COMMANDS: &[(&str, &str)] = &[
    (
        "new-session",
        "Create a detached session (an Orbix workspace)",
    ),
    ("new-window", "Create a window (a tab) in a session"),
    ("split-window", "Split a pane right (-h) or down (-v)"),
    ("send-keys", "Send tmux key names or literal text to a pane"),
    (
        "capture-pane",
        "Print a pane's visible screen, or its last N rows",
    ),
    ("list-panes", "List panes in a tmux format"),
    ("list-windows", "List windows (tabs) in a tmux format"),
    (
        "list-sessions",
        "List sessions (workspaces) in a tmux format",
    ),
    (
        "has-session",
        "Exit 0 when a session exists, 1 when it does not",
    ),
    ("display-message", "Print one tmux format for a pane"),
    ("kill-pane", "Close a pane"),
    ("kill-window", "Close a window (tab)"),
    ("rename-window", "Rename a window (tab)"),
];

/// The command tree for `orbix --help` and shell completions. The shim parses
/// its own arguments, tmux style, so the leaves declare no options.
pub(crate) fn spec_command() -> clap::Command {
    COMMANDS.iter().fold(
        clap::Command::new("tmux")
            .about("Drive Orbix with tmux commands: sessions are workspaces, windows are tabs")
            .subcommand_required(true)
            .arg_required_else_help(true)
            .allow_external_subcommands(true),
        |command, (name, about)| {
            command.subcommand(
                clap::Command::new(name)
                    .about(*about)
                    .allow_external_subcommands(true)
                    .disable_help_flag(true),
            )
        },
    )
}

impl Command {
    /// The commands the shim answers, for `orbix tmux --help`.
    const HELP: &str = "usage: orbix tmux <command> [args]\n\ncommands: new-session, new-window, split-window, send-keys, capture-pane, list-panes, list-windows, list-sessions, has-session, display-message, kill-pane, kill-window, rename-window\nsessions are Orbix workspaces, windows are tabs, panes are panes; pass a session as `orbix --session NAME tmux …`";

    fn parse(args: &[String]) -> Result<Self> {
        if matches!(args.first().map(String::as_str), Some("--help" | "help")) {
            return Ok(Command {
                name: "help",
                args: Vec::new(),
            });
        }
        let index = 0;
        if let Some(arg) = args.get(index) {
            match arg.as_str() {
                "-V" | "--version" => {
                    return Ok(Command {
                        name: "version",
                        args: Vec::new(),
                    })
                }
                // tmux's own global options select a server or a config file; Orbix takes the
                // session as `orbix --session NAME tmux …`.
                "-L" => {
                    let name = args.get(1).map(String::as_str).unwrap_or("NAME");
                    return Err(TmuxError::Unsupported(format!(
                        "-L {name}: pass the session as `orbix --session {name} tmux …`"
                    )));
                }
                other if other.starts_with('-') && other != "--" => {
                    return Err(TmuxError::Unsupported(format!(
                        "{other}: pass a session as `orbix --session NAME tmux …`"
                    )));
                }
                _ => {}
            }
        }
        let Some(name) = args.get(index).map(String::as_str) else {
            return Err(TmuxError::Unsupported("a command name".into()));
        };
        let Some(name) = COMMANDS
            .iter()
            .map(|(known, _)| *known)
            .find(|known| *known == name)
        else {
            return Err(TmuxError::Unsupported(name.to_owned()));
        };
        Ok(Command {
            name,
            args: args[index + 1..].to_vec(),
        })
    }

    /// `help` and `version` answer from the binary alone; everything else needs the server.
    fn offline(&self) -> Result<Option<String>> {
        match self.name {
            "help" => Ok(Some(Command::HELP.to_owned())),
            "version" => Ok(Some(format!(
                "{VERSION_PREFIX}{}",
                crate::build_info::version()
            ))),
            _ => Ok(None),
        }
    }

    /// The text the command prints, including its trailing newlines.
    fn run(self, session: &Session) -> Result<String> {
        let mut out = String::new();
        match self.name {
            "new-session" => new_session(&self.args, session, &mut out)?,
            "new-window" => new_window(&self.args, session, &mut out)?,
            "split-window" => split_window(&self.args, session, &mut out)?,
            "send-keys" => send_keys(&self.args, session)?,
            "capture-pane" => capture_pane(&self.args, session, &mut out)?,
            "list-panes" => list_panes(&self.args, session, &mut out)?,
            "list-windows" => list_windows(&self.args, session, &mut out)?,
            "list-sessions" => list_sessions(&self.args, session, &mut out)?,
            "has-session" => has_session(&self.args, session)?,
            "display-message" => display_message(&self.args, session, &mut out)?,
            "kill-pane" => kill_pane(&self.args, session)?,
            "kill-window" => kill_window(&self.args, session)?,
            "rename-window" => rename_window(&self.args, session)?,
            other => return Err(TmuxError::Unsupported(other.to_owned())),
        }
        Ok(out)
    }
}

/// tmux-style arguments: options (with their value when they take one) and the command words.
struct Args {
    options: Vec<(String, Option<String>)>,
    words: Vec<String>,
}

impl Args {
    /// `value_options` take the next token (or an attached `=value`) as their value.
    /// Option names keep their leading dash, so `-d` and `--dir` never collide.
    fn parse(args: &[String], value_options: &[&str]) -> Result<Self> {
        let mut options = Vec::new();
        let mut words = Vec::new();
        let mut index = 0;
        while let Some(arg) = args.get(index) {
            if arg == "--" {
                words.extend_from_slice(&args[index + 1..]);
                break;
            }
            if arg == "-" || !arg.starts_with('-') {
                words.push(arg.clone());
                index += 1;
                continue;
            }
            let (name, attached) = match arg.split_once('=') {
                Some((name, value)) if value_options.contains(&name) => (name, Some(value)),
                _ => (arg.as_str(), None),
            };
            if let Some(value) = attached {
                options.push((name.to_owned(), Some(value.to_owned())));
            } else if value_options.contains(&name) {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| TmuxError::Unsupported(format!("{name} without a value")))?;
                options.push((name.to_owned(), Some(value.clone())));
                index += 1;
            } else {
                options.push((name.to_owned(), None));
            }
            index += 1;
        }
        Ok(Args { options, words })
    }

    fn flag(&self, name: &str) -> bool {
        self.options.iter().any(|(option, _)| option == name)
    }

    fn value(&self, name: &str) -> Option<&str> {
        self.options
            .iter()
            .rev()
            .find(|(option, _)| option == name)
            .and_then(|(_, value)| value.as_deref())
    }

    /// The first option outside `allowed`, if any.
    fn unknown(&self, allowed: &[&str]) -> Option<&str> {
        self.options
            .iter()
            .map(|(name, _)| name.as_str())
            .find(|name| !allowed.contains(name))
    }

    /// Refuses the first option outside `allowed`, named with the command that got it.
    fn check(&self, command: &str, allowed: &[&str]) -> Result<()> {
        match self.unknown(allowed) {
            Some(unknown) => Err(TmuxError::Unsupported(format!("{command} {unknown}"))),
            None => Ok(()),
        }
    }
}

/// The tmux target syntax over Orbix ids: `session`, `session:window`,
/// `session:window.pane`, `%N`, or an Orbix `w1`, `w1:t1`, `w1:p1`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Target {
    /// The focused workspace's active tab, like tmux's "current window".
    Implicit,
    Session(String),
    Window {
        session: Option<String>,
        window: String,
    },
    Pane {
        session: Option<String>,
        window: Option<String>,
        pane: String,
    },
}

impl Target {
    fn parse(raw: Option<&str>) -> Self {
        let Some(raw) = raw.filter(|raw| !raw.is_empty()) else {
            return Target::Implicit;
        };
        if raw.starts_with('%') {
            return Target::Pane {
                session: None,
                window: None,
                pane: raw.to_owned(),
            };
        }
        if let Some((workspace, tail)) = orbix_id(raw) {
            // `w1:pA` names one pane wherever it is; `w1:tA` one tab of one workspace.
            return if tail.starts_with('p') {
                Target::Pane {
                    session: None,
                    window: None,
                    pane: raw.to_owned(),
                }
            } else {
                Target::Window {
                    session: Some(workspace.to_owned()),
                    window: tail.to_owned(),
                }
            };
        }
        let mut parts = raw.split(':');
        let session = parts
            .next()
            .filter(|part| !part.is_empty())
            .map(str::to_owned);
        let Some(rest) = parts.next() else {
            return Target::Session(session.unwrap_or_default());
        };
        let (window, pane) = match rest.rsplit_once('.') {
            Some((window, pane)) if !pane.is_empty() => (window, Some(pane)),
            _ => (rest, parts.next().filter(|pane| !pane.is_empty())),
        };
        let window = (!window.is_empty()).then(|| window.to_owned());
        match pane {
            Some(pane) => Target::Pane {
                session,
                window,
                pane: pane.to_owned(),
            },
            None => Target::Window {
                session,
                window: window.unwrap_or_default(),
            },
        }
    }

    fn implicit(&self) -> bool {
        matches!(self, Target::Implicit)
    }

    fn text(&self) -> String {
        match self {
            Target::Implicit => String::new(),
            Target::Session(name) => name.clone(),
            Target::Window { session, window } => {
                format!("{}:{window}", session.clone().unwrap_or_default())
            }
            Target::Pane {
                session,
                window,
                pane,
            } => format!(
                "{}:{}.{pane}",
                session.clone().unwrap_or_default(),
                window.clone().unwrap_or_default()
            ),
        }
    }
}

/// An Orbix tab or pane id, `w{ws}:t{tab}` or `w{ws}:p{pane}`, as its workspace part and
/// its `t`/`p` part; `None` unless both numbers are written in the bijective alphabet of
/// `encode_public_number` (`1`-`9`, then `A`, `B`, …), so the 10th pane of `w1` is `w1:pA`.
fn orbix_id(raw: &str) -> Option<(&str, &str)> {
    let (workspace, tail) = raw.split_once(':')?;
    if !matches!(tail.as_bytes().first(), Some(b'p' | b't')) {
        return None;
    }
    public_workspace_number(workspace)?;
    // `decode_public_number("")` reads 0, so an empty number must not pass.
    if tail[1..].is_empty() {
        return None;
    }
    decode_public_number(&tail[1..])?;
    Some((workspace, tail))
}

/// The session as the shim sees it: every workspace with its tabs and panes, read once per command.
struct Session {
    workspaces: Vec<WorkspaceInfo>,
    tabs: Vec<TabInfo>,
    panes: Vec<PaneInfo>,
}

impl Session {
    fn connect() -> Result<Self> {
        let workspaces: Vec<WorkspaceInfo> = list(
            &Request {
                id: "cli:tmux:workspaces".into(),
                method: Method::WorkspaceList(EmptyParams::default()),
            },
            "workspaces",
        )?;
        let mut tabs = Vec::new();
        let mut panes = Vec::new();
        for workspace in &workspaces {
            let mut listed: Vec<TabInfo> = list(
                &Request {
                    id: "cli:tmux:tabs".into(),
                    method: Method::TabList(TabListParams {
                        workspace_id: Some(workspace.workspace_id.clone()),
                    }),
                },
                "tabs",
            )?;
            tabs.append(&mut listed);
            let mut listed: Vec<PaneInfo> = list(
                &Request {
                    id: "cli:tmux:panes".into(),
                    method: Method::PaneList(PaneListParams {
                        workspace_id: Some(workspace.workspace_id.clone()),
                    }),
                },
                "panes",
            )?;
            panes.append(&mut listed);
        }
        Ok(Session {
            workspaces,
            tabs,
            panes,
        })
    }

    fn workspace(&self, workspace_id: &str) -> Option<&WorkspaceInfo> {
        self.workspaces
            .iter()
            .find(|workspace| workspace.workspace_id == workspace_id)
    }

    fn workspace_named(&self, name: &str) -> Result<&WorkspaceInfo> {
        self.workspaces
            .iter()
            .find(|workspace| workspace.label == name || workspace.workspace_id == name)
            .ok_or_else(|| TmuxError::CantFind("session", name.to_owned()))
    }

    fn focused_workspace(&self) -> Result<&WorkspaceInfo> {
        self.workspaces
            .iter()
            .find(|workspace| workspace.focused)
            .or_else(|| self.workspaces.first())
            .ok_or_else(|| TmuxError::CantFind("session", "any session".into()))
    }

    fn tabs_of<'a>(&'a self, workspace_id: &'a str) -> impl Iterator<Item = &'a TabInfo> {
        self.tabs
            .iter()
            .filter(move |tab| tab.workspace_id == workspace_id)
    }

    fn active_tab<'a>(&'a self, workspace: &'a WorkspaceInfo) -> Option<&'a TabInfo> {
        self.tabs_of(&workspace.workspace_id)
            .find(|tab| tab.tab_id == workspace.active_tab_id || tab.focused)
    }

    fn panes_of_tab<'a>(&'a self, tab_id: &'a str) -> impl Iterator<Item = &'a PaneInfo> {
        self.panes.iter().filter(move |pane| pane.tab_id == tab_id)
    }

    /// The `%N` id a pane is listed under; `Err` when a number of the pane's id
    /// has outgrown the stride, which would give two panes one id.
    fn tmux_pane_id(&self, pane: &PaneInfo) -> Result<String> {
        let number = |what: &str, value: Option<usize>| {
            value.ok_or_else(|| {
                TmuxError::Unexpected(format!("the pane id {} names no {what}", pane.pane_id))
            })
        };
        let workspace = number("workspace", public_workspace_number(&pane.workspace_id))?;
        let pane = number("pane", pane_number(pane))?;
        if pane as u64 >= PANE_ID_STRIDE {
            return Err(TmuxError::Unexpected(format!(
                "pane number {pane} reaches the %N stride {PANE_ID_STRIDE}; its id would collide"
            )));
        }
        Ok(format!(
            "%{}",
            workspace as u64 * PANE_ID_STRIDE + pane as u64
        ))
    }
}

/// The public pane number of an Orbix pane id `wN:pM`: `M` as `decode_public_number`
/// reads it, so the 10th pane of a workspace is 10 and its id says `pA`.
fn pane_number(pane: &PaneInfo) -> Option<usize> {
    pane.pane_id
        .rsplit_once(":p")
        .and_then(|(_, n)| decode_public_number(n))
}

/// The tab a tmux window target names: by label, by its number in decimal, by the
/// `t{number}` of its id, or by that number as its id writes it (`A` for 10).
fn tab_matches(tab: &TabInfo, workspace_id: &str, window: &str) -> bool {
    tab.label == window
        || tab.number.to_string() == window
        || tab.tab_id == format!("{workspace_id}:{window}")
        || decode_public_number(window) == Some(tab.number)
}

/// The pane a tmux pane target names: by label, by its public number in decimal (what
/// `#{pane_index}` prints), or by that number as its id writes it (`A` for 10). A
/// decimal number wins when both spellings fit different panes, as in tmux.
/// The pane a target names among `panes`: a decimal pane number wins over a
/// label and over an alphabet-encoded public number, whatever the list order,
/// so `11` is pane 11 and never pane 33, whose public number is also `11`.
fn find_pane<'a>(panes: &[&'a PaneInfo], wanted: &str) -> Option<&'a PaneInfo> {
    panes
        .iter()
        .copied()
        .find(|pane| pane_number(pane).is_some_and(|number| number.to_string() == wanted))
        .or_else(|| {
            panes
                .iter()
                .copied()
                .find(|pane| pane_matches(pane, wanted))
        })
}

fn pane_matches(pane: &PaneInfo, wanted: &str) -> bool {
    let Some(number) = pane_number(pane) else {
        return pane.label.as_deref() == Some(wanted);
    };
    number.to_string() == wanted
        || pane.label.as_deref() == Some(wanted)
        || decode_public_number(wanted) == Some(number)
}

fn send(request: &Request) -> Result<Value> {
    let response = super::send_request(request)?;
    if response.get("error").is_some() {
        return Err(TmuxError::Api(response));
    }
    Ok(response["result"].clone())
}

fn list<T: serde::de::DeserializeOwned>(request: &Request, key: &str) -> Result<Vec<T>> {
    serde_json::from_value(send(request)?[key].clone())
        .map_err(|error| TmuxError::Unexpected(format!("the {key} list was not readable: {error}")))
}

/// What a target resolved to: the workspace, and when the target is finer, its tab and pane.
#[derive(Clone, Copy)]
struct Resolved<'a> {
    workspace: &'a WorkspaceInfo,
    tab: Option<&'a TabInfo>,
    pane: Option<&'a PaneInfo>,
}

impl<'a> Resolved<'a> {
    fn tab(&self) -> Result<&'a TabInfo> {
        self.tab
            .ok_or_else(|| TmuxError::CantFind("window", "the current window".into()))
    }

    fn pane(&self) -> Result<&'a PaneInfo> {
        self.pane
            .ok_or_else(|| TmuxError::CantFind("pane", "the current pane".into()))
    }
}

/// Resolves one target; a session or window target stops at that level.
fn resolve_one<'a>(session: &'a Session, target: &Target) -> Result<Resolved<'a>> {
    // An Orbix pane id or `%N` names one pane wherever it is.
    if let Target::Pane { pane, .. } = target {
        if let Some(pane) = orbix_pane(session, pane) {
            return Ok(Resolved {
                workspace: session.workspace(&pane.workspace_id).ok_or_else(|| {
                    TmuxError::Unexpected("a pane outside every workspace".into())
                })?,
                tab: session.tabs.iter().find(|tab| tab.tab_id == pane.tab_id),
                pane: Some(pane),
            });
        }
    }
    let workspace = match target {
        Target::Implicit => session.focused_workspace()?,
        Target::Session(name) => session.workspace_named(name)?,
        Target::Window {
            session: Some(name),
            ..
        }
        | Target::Pane {
            session: Some(name),
            ..
        } => session.workspace_named(name)?,
        Target::Window { session: None, .. } | Target::Pane { session: None, .. } => {
            session.focused_workspace()?
        }
    };
    let tab = match target {
        Target::Implicit | Target::Pane { window: None, .. } => session.active_tab(workspace),
        Target::Window { window, .. }
        | Target::Pane {
            window: Some(window),
            ..
        } => Some(
            session
                .tabs_of(&workspace.workspace_id)
                .find(|tab| tab_matches(tab, &workspace.workspace_id, window))
                .ok_or_else(|| TmuxError::CantFind("window", window.clone()))?,
        ),
        Target::Session(_) => session.active_tab(workspace),
    };
    let pane = match target {
        Target::Pane { pane, .. } => {
            let tab =
                tab.ok_or_else(|| TmuxError::CantFind("window", "the current window".into()))?;
            Some(
                find_pane(&session.panes_of_tab(&tab.tab_id).collect::<Vec<_>>(), pane)
                    .ok_or_else(|| TmuxError::CantFind("pane", pane.clone()))?,
            )
        }
        _ => None,
    };
    Ok(Resolved {
        workspace,
        tab,
        pane,
    })
}

/// Every pane a `list-panes` target covers: one pane, a window's panes, or with `-a` every pane.
fn resolve_panes<'a>(
    session: &'a Session,
    target: &Target,
    all: bool,
) -> Result<Vec<Resolved<'a>>> {
    if all {
        return session
            .panes
            .iter()
            .map(|pane| {
                Ok(Resolved {
                    workspace: session.workspace(&pane.workspace_id).ok_or_else(|| {
                        TmuxError::Unexpected("a pane outside every workspace".into())
                    })?,
                    tab: session.tabs.iter().find(|tab| tab.tab_id == pane.tab_id),
                    pane: Some(pane),
                })
            })
            .collect();
    }
    let resolved = resolve_one(session, target)?;
    if resolved.pane.is_some() {
        return Ok(vec![resolved]);
    }
    let tab = resolved.tab()?;
    Ok(session
        .panes_of_tab(&tab.tab_id)
        .map(|pane| Resolved {
            pane: Some(pane),
            tab: Some(tab),
            ..resolved
        })
        .collect())
}

/// The pane an Orbix pane id or a `%N` id names.
fn orbix_pane<'a>(session: &'a Session, pane: &str) -> Option<&'a PaneInfo> {
    session
        .panes
        .iter()
        .find(|candidate| candidate.pane_id == pane)
        .or_else(|| {
            let number = pane.strip_prefix('%')?.parse::<u64>().ok()?;
            let workspace_number = usize::try_from(number / PANE_ID_STRIDE).ok()?;
            let wanted = usize::try_from(number % PANE_ID_STRIDE).ok()?;
            let workspace = session.workspaces.iter().find(|workspace| {
                public_workspace_number(&workspace.workspace_id) == Some(workspace_number)
            })?;
            session.panes.iter().find(|candidate| {
                candidate.workspace_id == workspace.workspace_id
                    && pane_number(candidate) == Some(wanted)
            })
        })
}

/// Substitutes every `#{name}` with its value; an unknown name is refused, never blanked.
fn expand(format: &str, values: &BTreeMap<&str, String>) -> Result<String> {
    let mut expanded = String::with_capacity(format.len());
    let mut rest = format;
    while let Some((before, after)) = rest.split_once("#{") {
        expanded.push_str(before);
        let (name, tail) = after
            .split_once('}')
            .ok_or_else(|| TmuxError::Unsupported(format!("#{after}")))?;
        expanded.push_str(
            values
                .get(name)
                .ok_or_else(|| TmuxError::Unsupported(format!("#{{{name}}}")))?,
        );
        rest = tail;
    }
    expanded.push_str(rest);
    Ok(expanded)
}

/// The pane a tab has focused, from its layout; the layout names any pane of the tab.
fn tab_focused_pane_id(session: &Session, tab: &TabInfo) -> Result<String> {
    let Some(pane) = session.panes_of_tab(&tab.tab_id).next() else {
        return Err(TmuxError::CantFind("pane", "the current pane".into()));
    };
    let layout = send(&Request {
        id: "cli:tmux:layout".into(),
        method: Method::PaneLayout(PaneLayoutParams {
            pane_id: Some(pane.pane_id.clone()),
        }),
    })?;
    layout["layout"]["focused_pane_id"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| TmuxError::Unexpected("pane.layout named no focused pane".into()))
}

/// The title tmux would show for a pane: its label, else its terminal title, else its cwd.
fn pane_title(pane: &PaneInfo) -> String {
    pane.label
        .clone()
        .or_else(|| pane.terminal_title.clone())
        .or_else(|| pane.cwd.clone())
        .unwrap_or_default()
}

type Row = BTreeMap<&'static str, String>;

/// One row per pane with every value the formats name, in `list-panes` order.
fn pane_rows(session: &Session, resolved: &[Resolved<'_>]) -> Result<Vec<Row>> {
    let mut rows = Vec::with_capacity(resolved.len());
    for item in resolved {
        let pane = item.pane()?;
        let tab = item.tab()?;
        let layout = send(&Request {
            id: "cli:tmux:layout".into(),
            method: Method::PaneLayout(PaneLayoutParams {
                pane_id: Some(pane.pane_id.clone()),
            }),
        })?;
        let rect = layout["layout"]["panes"]
            .as_array()
            .and_then(|panes| {
                panes
                    .iter()
                    .find(|entry| entry["pane_id"] == pane.pane_id)
                    .map(|entry| entry["rect"].clone())
            })
            .ok_or_else(|| TmuxError::Unexpected("pane.layout did not describe the pane".into()))?;
        let processes = send(&Request {
            id: "cli:tmux:process-info".into(),
            method: Method::PaneProcessInfo(PaneProcessInfoParams {
                pane_id: Some(pane.pane_id.clone()),
            }),
        })?;
        // A pane at its shell shows the shell; a running program shows the foreground process.
        let current_command = processes["process_info"]["foreground_processes"]
            .as_array()
            .and_then(|processes| processes.first())
            .and_then(|process| process["name"].as_str())
            .unwrap_or("sh");
        let mut values = Row::new();
        values.insert("pane_id", session.tmux_pane_id(pane)?);
        values.insert(
            "pane_index",
            pane_number(pane)
                .ok_or_else(|| {
                    TmuxError::Unexpected(format!("the pane id {} names no pane", pane.pane_id))
                })?
                .to_string(),
        );
        values.insert("pane_title", pane_title(pane));
        values.insert("pane_width", rect["width"].to_string());
        values.insert("pane_height", rect["height"].to_string());
        // tmux's active pane is the window's focused pane, whatever window is current.
        values.insert(
            "pane_active",
            if layout["layout"]["focused_pane_id"] == pane.pane_id {
                "1"
            } else {
                "0"
            }
            .into(),
        );
        values.insert("pane_current_command", current_command.to_owned());
        values.insert("pane_current_path", pane.cwd.clone().unwrap_or_default());
        values.insert("session_name", item.workspace.label.clone());
        values.insert("window_index", tab.number.to_string());
        values.insert("window_name", tab.label.clone());
        rows.push(values);
    }
    Ok(rows)
}

fn send_text(pane_id: &str, text: &str) -> Result<()> {
    if text.is_empty() {
        return Ok(());
    }
    send(&Request {
        id: "cli:tmux:send-text".into(),
        method: Method::PaneSendText(PaneSendTextParams {
            pane_id: pane_id.to_owned(),
            text: text.to_owned(),
        }),
    })?;
    Ok(())
}

fn send_keys_request(pane_id: &str, keys: &[String]) -> Result<()> {
    if keys.is_empty() {
        return Ok(());
    }
    send(&Request {
        id: "cli:tmux:send-keys".into(),
        method: Method::PaneSendKeys(PaneSendKeysParams {
            pane_id: pane_id.to_owned(),
            keys: keys.to_vec(),
        }),
    })?;
    Ok(())
}

/// Runs a tmux `[cmd]` in a pane as tmux does: an Orbix pane always owns a shell, so the
/// words are typed into it joined with spaces and Enter is pressed, like `orbix pane run`.
fn run_command_words(pane_id: &str, words: &[String]) -> Result<()> {
    if words.is_empty() {
        return Ok(());
    }
    send(&Request {
        id: "cli:tmux:run".into(),
        method: Method::PaneSendInput(PaneSendInputParams {
            pane_id: pane_id.to_owned(),
            text: words.join(" "),
            keys: vec!["enter".to_owned()],
        }),
    })?;
    Ok(())
}

/// tmux refuses a session or window name no target could spell back: the target
/// syntax splits names on `:` and `.`, and `%` starts a pane id. An empty name is
/// no name either.
fn check_name(command: &str, flag: &str, name: &str) -> Result<()> {
    if name.is_empty() || name.contains([':', '.']) || name.starts_with('%') {
        return Err(TmuxError::Unsupported(format!(
            "{command} {flag} {name:?}: a session or window name cannot be empty, start with '%', or contain ':' or '.'"
        )));
    }
    Ok(())
}

/// The `pane_id` of a `workspace.create` or `tab.create` result.
fn created_root_pane(created: &Value, what: &str) -> Result<String> {
    created["root_pane"]["pane_id"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| TmuxError::Unexpected(format!("{what} answered without a root pane")))
}

fn new_session(args: &[String], session: &Session, out: &mut String) -> Result<()> {
    let args = Args::parse(args, &["-s", "-c", "-x", "-y"])?;
    args.check("new-session", &["-d", "-s", "-c", "-x", "-y"])?;
    if !args.flag("-d") {
        return Err(TmuxError::Unsupported(
            "new-session without -d: Orbix sessions are detached; attach with `orbix session attach <name>`".into(),
        ));
    }
    for flag in ["-x", "-y"] {
        if let Some(size) = args.value(flag) {
            return Err(TmuxError::Unsupported(format!(
                "new-session {flag} {size}: a pane's size is the server's `server.headless_cols` and `server.headless_rows`"
            )));
        }
    }
    let Some(name) = args.value("-s") else {
        return Err(TmuxError::Unsupported("new-session without -s NAME".into()));
    };
    check_name("new-session", "-s", name)?;
    // tmux refuses a second session with a taken name: `-t NAME` would otherwise hit the first.
    if session
        .workspaces
        .iter()
        .any(|workspace| workspace.label == name)
    {
        return Err(TmuxError::Duplicate("session", name.to_owned()));
    }
    let created = send(&Request {
        id: "cli:tmux:new-session".into(),
        method: Method::WorkspaceCreate(WorkspaceCreateParams {
            caller_pane_id: None,
            source_workspace_id: None,
            cwd: args.value("-c").map(str::to_owned),
            focus: false,
            label: Some(name.to_owned()),
            env: Default::default(),
        }),
    })?;
    run_command_words(
        &created_root_pane(&created, "workspace.create")?,
        &args.words,
    )?;
    out.push_str(name);
    out.push('\n');
    Ok(())
}

fn new_window(args: &[String], session: &Session, out: &mut String) -> Result<()> {
    let args = Args::parse(args, &["-n", "-t", "-c"])?;
    args.check("new-window", &["-d", "-n", "-t", "-c"])?;
    if let Some(name) = args.value("-n") {
        check_name("new-window", "-n", name)?;
    }
    let workspace = resolve_one(session, &Target::parse(args.value("-t")))?.workspace;
    let created = send(&Request {
        id: "cli:tmux:new-window".into(),
        method: Method::TabCreate(TabCreateParams {
            workspace_id: Some(workspace.workspace_id.clone()),
            caller_pane_id: None,
            cwd: args.value("-c").map(str::to_owned),
            focus: !args.flag("-d"),
            label: args.value("-n").map(str::to_owned),
            env: Default::default(),
        }),
    })?;
    run_command_words(&created_root_pane(&created, "tab.create")?, &args.words)?;
    let tab: TabInfo = serde_json::from_value(created["tab"].clone()).map_err(|error| {
        TmuxError::Unexpected(format!("tab.create answered without a tab: {error}"))
    })?;
    out.push_str(&format!("{}:{}\n", workspace.label, tab.number));
    Ok(())
}

fn split_window(args: &[String], session: &Session, out: &mut String) -> Result<()> {
    let args = Args::parse(args, &["-t", "-p", "-c"])?;
    args.check("split-window", &["-h", "-v", "-d", "-t", "-p", "-c"])?;
    if args.flag("-h") && args.flag("-v") {
        return Err(TmuxError::Unsupported("split-window -h with -v".into()));
    }
    let pane = active_pane(session, &Target::parse(args.value("-t")))?.pane()?;
    let ratio = match args.value("-p") {
        Some(percent) => match percent.parse::<f32>() {
            Ok(percent) if percent > 0.0 && percent < 100.0 => Some(percent / 100.0),
            _ => return Err(TmuxError::Unsupported(format!("split-window -p {percent}"))),
        },
        None => None,
    };
    let split = send(&Request {
        id: "cli:tmux:split-window".into(),
        method: Method::PaneSplit(PaneSplitParams {
            workspace_id: Some(pane.workspace_id.clone()),
            target_pane_id: Some(pane.pane_id.clone()),
            direction: if args.flag("-v") {
                SplitDirection::Down
            } else {
                SplitDirection::Right
            },
            ratio,
            cwd: args.value("-c").map(str::to_owned),
            focus: !args.flag("-d"),
            right_click: Default::default(),
            env: Default::default(),
            caller_pane_id: None,
            grants: None,
        }),
    })?;
    let new_pane: PaneInfo = serde_json::from_value(split["pane"].clone()).map_err(|error| {
        TmuxError::Unexpected(format!("pane.split answered without a pane: {error}"))
    })?;
    run_command_words(&new_pane.pane_id, &args.words)?;
    out.push_str(&session.tmux_pane_id(&new_pane)?);
    out.push('\n');
    Ok(())
}

/// A tmux key name with no Orbix key: a modifier chord the shim does not map (`C-Up`,
/// `M-Enter`, `S-Left`, `C-S-a`) or a function key past `F12`. `orbix_key` answers `None`
/// for it as for any literal word, so `send-keys` refuses it rather than typing the name,
/// which would run a command called `C-Up`.
fn unmapped_key_name(word: &str) -> bool {
    if orbix_key(word).is_some() {
        return false;
    }
    let modifier_chord = word
        .as_bytes()
        .first()
        .is_some_and(|first| matches!(first, b'C' | b'M' | b'A' | b'S'))
        && word[1..].starts_with('-');
    let function_key = word
        .strip_prefix('F')
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()));
    modifier_chord || function_key
}

/// A tmux key name in Orbix's `pane send-keys` vocabulary; `None` for a literal word.
fn orbix_key(name: &str) -> Option<String> {
    let named = match name {
        "Enter" => "enter",
        "Escape" => "escape",
        "Space" => "space",
        "Tab" => "tab",
        "BSpace" => "backspace",
        "Up" => "up",
        "Down" => "down",
        "Left" => "left",
        "Right" => "right",
        "DC" => "delete",
        "Home" => "home",
        "End" => "end",
        "PPage" => "pageup",
        "NPage" => "pagedown",
        "IC" => "insert",
        other => {
            let chord = |prefix: &str, modifier: &str| {
                other
                    .strip_prefix(prefix)
                    .filter(|key| key.len() == 1 && key.as_bytes()[0].is_ascii_lowercase())
                    .map(|key| format!("{modifier}+{key}"))
            };
            return chord("C-", "ctrl")
                .or_else(|| chord("M-", "alt"))
                .or_else(|| {
                    other
                        .strip_prefix('F')
                        .and_then(|digits| digits.parse::<u8>().ok())
                        .filter(|number| (1..=12).contains(number))
                        .map(|number| format!("f{number}"))
                });
        }
    };
    Some(named.to_owned())
}

fn send_keys(args: &[String], session: &Session) -> Result<()> {
    let args = Args::parse(args, &["-t"])?;
    args.check("send-keys", &["-t", "-l"])?;
    let pane = active_pane(session, &Target::parse(args.value("-t")))?.pane()?;
    let literal = args.flag("-l");
    // Every word is validated before anything is sent, as tmux does: a refused
    // key name leaves the pane untouched.
    if let Some(word) = args
        .words
        .iter()
        .find(|word| !literal && unmapped_key_name(word))
    {
        return Err(TmuxError::Unsupported(format!(
            "send-keys {word}: no Orbix key maps this tmux key name; -l sends it as literal text"
        )));
    }
    // Consecutive literals share one send-text and consecutive keys one send-keys.
    let mut text = String::new();
    let mut keys: Vec<String> = Vec::new();
    for word in &args.words {
        match if literal { None } else { orbix_key(word) } {
            Some(key) => {
                send_text(&pane.pane_id, &std::mem::take(&mut text))?;
                keys.push(key);
            }
            None => {
                send_keys_request(&pane.pane_id, &std::mem::take(&mut keys))?;
                text.push_str(word);
            }
        }
    }
    send_text(&pane.pane_id, &text)?;
    send_keys_request(&pane.pane_id, &keys)
}

fn capture_pane(args: &[String], session: &Session, out: &mut String) -> Result<()> {
    let args = Args::parse(args, &["-t", "-S"])?;
    args.check("capture-pane", &["-p", "-t", "-S"])?;
    if !args.flag("-p") {
        return Err(TmuxError::Unsupported("capture-pane without -p".into()));
    }
    let pane = active_pane(session, &Target::parse(args.value("-t")))?.pane()?;
    // `-S -N` reaches N rows above the visible screen; Orbix reads the last N rendered rows.
    let (source, lines) = match args.value("-S") {
        None => (ReadSource::Visible, None),
        Some(start) => match start
            .strip_prefix('-')
            .and_then(|lines| lines.parse::<u32>().ok())
        {
            Some(lines) => (ReadSource::Recent, Some(lines)),
            None => return Err(TmuxError::Unsupported(format!("capture-pane -S {start}"))),
        },
    };
    let read = send(&Request {
        id: "cli:tmux:capture-pane".into(),
        method: Method::PaneRead(PaneReadParams {
            pane_id: pane.pane_id.clone(),
            source,
            lines,
            format: ReadFormat::Text,
            strip_ansi: true,
            intent: ReadIntent::Interactive,
            since: None,
            json: false,
        }),
    })?;
    out.push_str(read["read"]["text"].as_str().unwrap_or_default());
    Ok(())
}

fn list_panes(args: &[String], session: &Session, out: &mut String) -> Result<()> {
    let args = Args::parse(args, &["-t", "-F"])?;
    args.check("list-panes", &["-t", "-a", "-F"])?;
    let all = args.flag("-a");
    let target = Target::parse(args.value("-t"));
    if all && !target.implicit() {
        return Err(TmuxError::Unsupported("list-panes -a with -t".into()));
    }
    let format = args.value("-F").unwrap_or(LIST_PANES_FORMAT);
    for row in pane_rows(session, &resolve_panes(session, &target, all)?)? {
        out.push_str(&expand(format, &row)?);
        out.push('\n');
    }
    Ok(())
}

fn list_windows(args: &[String], session: &Session, out: &mut String) -> Result<()> {
    let args = Args::parse(args, &["-t", "-F"])?;
    args.check("list-windows", &["-t", "-F"])?;
    let target = Target::parse(args.value("-t"));
    if matches!(target, Target::Pane { .. }) {
        return Err(TmuxError::Unsupported(
            "list-windows -t with a pane target".into(),
        ));
    }
    let workspace = resolve_one(session, &target)?.workspace;
    let format = args.value("-F").unwrap_or(LIST_WINDOWS_FORMAT);
    for tab in session.tabs_of(&workspace.workspace_id) {
        let mut values = Row::new();
        values.insert("window_index", tab.number.to_string());
        values.insert("window_name", tab.label.clone());
        values.insert("window_panes", tab.pane_count.to_string());
        values.insert("window_active", if tab.focused { "1" } else { "0" }.into());
        values.insert("session_name", workspace.label.clone());
        out.push_str(&expand(format, &values)?);
        out.push('\n');
    }
    Ok(())
}

fn list_sessions(args: &[String], session: &Session, out: &mut String) -> Result<()> {
    let args = Args::parse(args, &["-F"])?;
    args.check("list-sessions", &["-F"])?;
    let format = args.value("-F").unwrap_or(LIST_SESSIONS_FORMAT);
    for workspace in &session.workspaces {
        let mut values = Row::new();
        values.insert("session_name", workspace.label.clone());
        values.insert("session_windows", workspace.tab_count.to_string());
        values.insert("session_attached", "0".into());
        out.push_str(&expand(format, &values)?);
        out.push('\n');
    }
    Ok(())
}

fn has_session(args: &[String], session: &Session) -> Result<()> {
    let args = Args::parse(args, &["-t"])?;
    args.check("has-session", &["-t"])?;
    match Target::parse(args.value("-t")) {
        Target::Implicit => Ok(()),
        Target::Session(name) => session.workspace_named(&name).map(|_| ()),
        target => Err(TmuxError::Unsupported(format!(
            "has-session -t {}",
            target.text()
        ))),
    }
}

/// The pane a pane-level command targets, as tmux picks it: the named pane, else the active
/// pane of the target window.
fn active_pane<'a>(session: &'a Session, target: &Target) -> Result<Resolved<'a>> {
    let resolved = resolve_one(session, target)?;
    if resolved.pane.is_some() {
        return Ok(resolved);
    }
    let tab = resolved.tab()?;
    let focused = tab_focused_pane_id(session, tab)?;
    let pane = session
        .panes_of_tab(&tab.tab_id)
        .find(|pane| pane.pane_id == focused)
        .or_else(|| session.panes_of_tab(&tab.tab_id).next());
    Ok(Resolved {
        pane,
        tab: Some(tab),
        ..resolved
    })
}

fn display_message(args: &[String], session: &Session, out: &mut String) -> Result<()> {
    let args = Args::parse(args, &["-t", "-F"])?;
    args.check("display-message", &["-p", "-t", "-F"])?;
    if !args.flag("-p") {
        return Err(TmuxError::Unsupported("display-message without -p".into()));
    }
    let format = args.value("-F").unwrap_or(DISPLAY_FORMAT);
    let resolved = active_pane(session, &Target::parse(args.value("-t")))?;
    let row = pane_rows(session, &[resolved])?
        .into_iter()
        .next()
        .ok_or_else(|| TmuxError::Unexpected("the target pane has no row".into()))?;
    out.push_str(&expand(format, &row)?);
    out.push('\n');
    Ok(())
}

fn kill_pane(args: &[String], session: &Session) -> Result<()> {
    let args = Args::parse(args, &["-t"])?;
    args.check("kill-pane", &["-t"])?;
    let pane = active_pane(session, &Target::parse(args.value("-t")))?.pane()?;
    send(&Request {
        id: "cli:tmux:kill-pane".into(),
        method: Method::PaneClose(PaneTarget {
            pane_id: pane.pane_id.clone(),
        }),
    })?;
    Ok(())
}

/// The tab a window-level command names: the target's window, else the current window.
fn window_target<'a>(session: &'a Session, target: &Target, command: &str) -> Result<&'a TabInfo> {
    if let Target::Pane { .. } = target {
        return Err(TmuxError::Unsupported(format!(
            "{command} -t {}",
            target.text()
        )));
    }
    resolve_one(session, target)?.tab()
}

fn kill_window(args: &[String], session: &Session) -> Result<()> {
    let args = Args::parse(args, &["-t"])?;
    args.check("kill-window", &["-t"])?;
    let tab = window_target(session, &Target::parse(args.value("-t")), "kill-window")?;
    send(&Request {
        id: "cli:tmux:kill-window".into(),
        method: Method::TabClose(TabTarget {
            tab_id: tab.tab_id.clone(),
        }),
    })?;
    Ok(())
}

fn rename_window(args: &[String], session: &Session) -> Result<()> {
    let args = Args::parse(args, &["-t", "-n"])?;
    args.check("rename-window", &["-t", "-n"])?;
    let Some(new_name) = args.value("-n") else {
        return Err(TmuxError::Unsupported(
            "rename-window without -n NAME".into(),
        ));
    };
    check_name("rename-window", "-n", new_name)?;
    let tab = window_target(session, &Target::parse(args.value("-t")), "rename-window")?;
    send(&Request {
        id: "cli:tmux:rename-window".into(),
        method: Method::TabRename(TabRenameParams {
            tab_id: tab.tab_id.clone(),
            label: new_name.to_owned(),
        }),
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).into()).collect()
    }

    #[test]
    fn targets_parse_the_tmux_syntax() {
        assert_eq!(Target::parse(None), Target::Implicit);
        assert_eq!(Target::parse(Some("proj")), Target::Session("proj".into()));
        assert_eq!(
            Target::parse(Some("proj:build")),
            Target::Window {
                session: Some("proj".into()),
                window: "build".into()
            }
        );
        assert_eq!(
            Target::parse(Some("proj:build.2")),
            Target::Pane {
                session: Some("proj".into()),
                window: Some("build".into()),
                pane: "2".into()
            }
        );
        assert_eq!(
            Target::parse(Some("proj:2")),
            Target::Window {
                session: Some("proj".into()),
                window: "2".into()
            }
        );
        assert_eq!(
            Target::parse(Some("%100002")),
            Target::Pane {
                session: None,
                window: None,
                pane: "%100002".into()
            }
        );
        assert_eq!(
            Target::parse(Some("w1:p2")),
            Target::Pane {
                session: None,
                window: None,
                pane: "w1:p2".into()
            }
        );
        // Orbix ids carry the bijective alphabet: the 10th pane of w1 is `w1:pA`.
        assert_eq!(
            Target::parse(Some("w1:pA")),
            Target::Pane {
                session: None,
                window: None,
                pane: "w1:pA".into()
            }
        );
        assert_eq!(
            Target::parse(Some("w1:tA")),
            Target::Window {
                session: Some("w1".into()),
                window: "tA".into()
            }
        );
        // A tmux session named like an Orbix id still resolves by label first.
        assert_eq!(orbix_id("w1:t1"), Some(("w1", "t1")));
        assert_eq!(orbix_id("wB:pZ"), Some(("wB", "pZ")));
        for not_an_id in ["w1", "worker", "w1:x1", "w1:p", "w 1:p1"] {
            assert_eq!(orbix_id(not_an_id), None, "{not_an_id}");
        }
    }

    #[test]
    fn key_names_map_to_orbix_keys_and_other_words_stay_literal() {
        for (tmux, orbix) in [
            ("Enter", "enter"),
            ("Escape", "escape"),
            ("Space", "space"),
            ("Tab", "tab"),
            ("BSpace", "backspace"),
            ("Up", "up"),
            ("Down", "down"),
            ("Left", "left"),
            ("Right", "right"),
            ("DC", "delete"),
            ("C-a", "ctrl+a"),
            ("C-z", "ctrl+z"),
            ("M-x", "alt+x"),
            ("F5", "f5"),
        ] {
            assert_eq!(orbix_key(tmux).as_deref(), Some(orbix), "{tmux}");
            assert!(!unmapped_key_name(tmux), "{tmux} maps");
        }
        for literal in ["ls", "-la", "hello world", "Enter ", "CAFÉ", "F", "Fx"] {
            assert_eq!(orbix_key(literal), None, "{literal}");
            assert!(!unmapped_key_name(literal), "{literal} is text");
        }
        for unmapped in [
            "C-Up", "M-Enter", "S-Left", "F13", "C-S-a", "C-", "A-1", "F0", "M-A", "C-1",
        ] {
            assert_eq!(orbix_key(unmapped), None, "{unmapped}");
            assert!(
                unmapped_key_name(unmapped),
                "{unmapped} is an unmapped key name"
            );
        }
    }

    #[test]
    fn names_a_target_could_not_spell_back_are_refused() {
        for name in ["", "a:b", "a.b", "%pane", ":"] {
            match check_name("new-session", "-s", name) {
                Err(TmuxError::Unsupported(what)) => {
                    assert!(what.starts_with("new-session -s "), "{what}")
                }
                other => panic!("{name:?} was accepted: {other:?}"),
            }
        }
        assert!(check_name("new-window", "-n", "build").is_ok());
        assert!(check_name("new-session", "-s", "w1").is_ok());
    }

    fn info<T: serde::de::DeserializeOwned>(fields: serde_json::Value) -> T {
        serde_json::from_value(fields).expect("a well-formed info")
    }

    /// A session with twelve panes in `w1` (`w1:p1`…`w1:p9`, `pA`, `pB`, `pC`) and one in
    /// `w2`; `reordered` puts `w2` first.
    fn session_with_thirteen_panes(reordered: bool) -> Session {
        let mut workspaces: Vec<WorkspaceInfo> = vec![
            info(serde_json::json!({
                "workspace_id": "w1", "number": 1, "label": "wide", "focused": true,
                "pane_count": 13, "tab_count": 1, "active_tab_id": "w1:t1", "agent_status": "unknown",
            })),
            info(serde_json::json!({
                "workspace_id": "w2", "number": 2, "label": "other", "focused": false,
                "pane_count": 1, "tab_count": 1, "active_tab_id": "w2:t1", "agent_status": "unknown",
            })),
        ];
        if reordered {
            workspaces.swap(0, 1);
            for (index, workspace) in workspaces.iter_mut().enumerate() {
                workspace.number = index + 1;
            }
        }
        let tabs = vec![
            info(serde_json::json!({
                "tab_id": "w1:t1", "workspace_id": "w1", "number": 1, "label": "main",
                "focused": true, "pane_count": 13, "agent_status": "unknown",
            })),
            info(serde_json::json!({
                "tab_id": "w2:t1", "workspace_id": "w2", "number": 1, "label": "main",
                "focused": true, "pane_count": 1, "agent_status": "unknown",
            })),
        ];
        let pane = |workspace_id: &str, suffix: &str| {
            info(serde_json::json!({
                "pane_id": format!("{workspace_id}:p{suffix}"), "terminal_id": format!("{workspace_id}-{suffix}"),
                "workspace_id": workspace_id, "tab_id": format!("{workspace_id}:t1"), "focused": false,
                "agent_status": "unknown", "revision": 0,
            }))
        };
        // Pane 33 (`X`, public number `11`) is listed first: a decimal target must
        // still find pane 11.
        let thirty_three = crate::workspace::encode_public_number(33);
        let mut panes: Vec<PaneInfo> = [
            thirty_three.as_str(),
            "1",
            "2",
            "3",
            "4",
            "5",
            "6",
            "7",
            "8",
            "9",
            "A",
            "B",
            "C",
        ]
        .iter()
        .map(|suffix| pane("w1", suffix))
        .collect();
        panes.push(pane("w2", "1"));
        Session {
            workspaces,
            tabs,
            panes,
        }
    }

    #[test]
    fn pane_ids_carry_public_numbers_and_survive_workspace_reordering() {
        let session = session_with_thirteen_panes(false);
        let ids: Vec<String> = session
            .panes
            .iter()
            .map(|pane| session.tmux_pane_id(pane).unwrap())
            .collect();
        assert_eq!(
            ids,
            [
                "%100033", "%100001", "%100002", "%100003", "%100004", "%100005", "%100006",
                "%100007", "%100008", "%100009", "%100010", "%100011", "%100012", "%200001"
            ]
            .map(String::from),
            "every pane has its own %N, spelled with its public number"
        );
        // The public number is what `#{pane_index}` prints, so `A` is pane 10.
        assert_eq!(pane_number(&session.panes[10]), Some(10));
        assert_eq!(pane_number(&session.panes[12]), Some(12));
        // Targeting the 10th pane by every spelling.
        for target in [
            "%100010",
            "w1:pA",
            "wide:.A",
            "wide:main.A",
            "wide:main.10",
            "wide:.10",
        ] {
            let resolved = resolve_one(&session, &Target::parse(Some(target)))
                .unwrap_or_else(|error| panic!("{target}: {error:?}"));
            assert_eq!(resolved.pane.unwrap().pane_id, "w1:pA", "{target}");
            assert_eq!(resolved.tab.unwrap().tab_id, "w1:t1", "{target}");
        }
        // Decimal wins over the alphabet when both fit: `11` is pane 11, not pane 33,
        // although pane 33 is listed first.
        assert_eq!(
            resolve_one(&session, &Target::parse(Some("wide:main.11")))
                .unwrap()
                .pane
                .unwrap()
                .pane_id,
            "w1:pB"
        );
        assert_eq!(
            orbix_pane(&session, "%200001").unwrap().pane_id,
            "w2:p1",
            "%N finds the workspace by its public number"
        );

        // `w2` moves to the front: nothing about `w1`'s panes changes.
        let reordered = session_with_thirteen_panes(true);
        assert_eq!(reordered.workspaces[0].workspace_id, "w2");
        let reordered_ids: Vec<String> = reordered
            .panes
            .iter()
            .map(|pane| reordered.tmux_pane_id(pane).unwrap())
            .collect();
        assert_eq!(reordered_ids, ids);
        for target in ["%100010", "%100001", "w1:pA"] {
            assert_eq!(
                orbix_pane(&reordered, target).unwrap().pane_id,
                orbix_pane(&session, target).unwrap().pane_id,
                "{target}"
            );
        }

        // A pane numbered past the stride would share an id with the next workspace.
        let far = crate::workspace::encode_public_number(PANE_ID_STRIDE as usize);
        let mut crowded = session_with_thirteen_panes(false);
        crowded.panes[11].pane_id = format!("w1:p{far}");
        assert!(matches!(
            crowded.tmux_pane_id(&crowded.panes[11]),
            Err(TmuxError::Unexpected(_))
        ));
    }

    #[test]
    fn args_split_options_from_words_and_name_unknown_ones() {
        let parsed = Args::parse(
            &args(&["-d", "-s", "proj", "-c", "/tmp", "echo", "hi", "--", "-x"]),
            &["-s", "-c"],
        )
        .unwrap();
        assert!(parsed.flag("-d"));
        assert_eq!(parsed.value("-s"), Some("proj"));
        assert_eq!(parsed.value("-c"), Some("/tmp"));
        assert_eq!(parsed.words, args(&["echo", "hi", "-x"]));
        assert_eq!(parsed.unknown(&["-d", "-s", "-c"]), None);
        assert_eq!(parsed.unknown(&["-d"]), Some("-s"));
        assert!(Args::parse(&args(&["-t"]), &["-t"]).is_err());
    }

    #[test]
    fn formats_expand_known_names_and_refuse_unknown_ones() {
        let mut values = Row::new();
        values.insert("pane_id", "%100001".into());
        assert_eq!(expand("#{pane_id}x", &values).unwrap(), "%100001x");
        assert_eq!(expand("#{pane_id}", &values).unwrap(), "%100001");
        assert!(matches!(
            expand("#{bogus}", &values),
            Err(TmuxError::Unsupported(_))
        ));
        assert!(matches!(
            expand("#{pane_id", &values),
            Err(TmuxError::Unsupported(_))
        ));
    }

    #[test]
    fn commands_outside_the_subset_are_unsupported_before_any_request() {
        for (input, expected) in [
            (vec!["attach", "-t", "proj"], "attach"),
            (vec!["-L", "other", "list-sessions"], "-L other"),
            (vec!["list-panes", "-z"], "list-panes -z"),
            (
                vec!["new-session", "-d", "-s", "x", "-x", "200"],
                "new-session -x 200",
            ),
            (vec!["new-session", "-s", "x"], "new-session without -d"),
        ] {
            let args: Vec<String> = input.iter().map(|value| (*value).into()).collect();
            let session = Session {
                workspaces: Vec::new(),
                tabs: Vec::new(),
                panes: Vec::new(),
            };
            let error = match Command::parse(&args) {
                Err(error) => error,
                Ok(command) => command.run(&session).unwrap_err(),
            };
            match error {
                TmuxError::Unsupported(what) => assert!(what.contains(expected), "{what}"),
                other => panic!("{other:?}"),
            }
        }
    }
}
