//! The `orbix_*` MCP tools: one table drives the `tools/list` schemas.

use serde_json::{json, Map, Value};

const STATUSES: &[&str] = &["idle", "working", "blocked", "done", "unknown"];
const SOURCES: &[&str] = &["visible", "recent", "recent-unwrapped", "detection"];
const DIRECTIONS: &[&str] = &["right", "down"];

const WAIT_TIMEOUT: &str = "Fail after this many milliseconds; it also bounds the call. Without timeout_ms the call is bounded by 10 minutes.";
const QUEUE: &str = "Tool calls run one at a time: another call queues behind this one (ping and cancellation stay responsive).";
const DELIVERY: &str = "The text is stored in the recipient's inbox and injected into its pane as `[message from <sender>] <text>` only when the recipient is settled (idle/done); a working, blocked, unknown, or still-starting recipient queues it until it next settles. Never injected into a blocked agent: a human must clear the dialog. no_inject stores it without injecting. interrupt injects now, except into blocked agents.";

pub(crate) struct Tool {
    pub(crate) name: &'static str,
    description: &'static str,
    inputs: &'static [&'static Input],
    /// May block until an agent settles: gets the queueing note.
    long_running: bool,
    /// Addresses agents: gets the message delivery rules.
    delivers_messages: bool,
}

#[derive(Clone, Copy)]
struct Input {
    name: &'static str,
    description: &'static str,
    kind: Kind,
    required: bool,
}

#[derive(Clone, Copy)]
enum Kind {
    Str,
    Bool,
    /// A positive integer.
    Number,
    Enum(&'static [&'static str]),
    EnumList(&'static [&'static str]),
    StrList,
    Object,
}

const fn input(name: &'static str, description: &'static str, kind: Kind) -> Input {
    Input {
        name,
        description,
        kind,
        required: false,
    }
}

const fn required(name: &'static str, description: &'static str, kind: Kind) -> Input {
    Input {
        name,
        description,
        kind,
        required: true,
    }
}

const fn option(name: &'static str, description: &'static str, kind: Kind) -> Input {
    input(name, description, kind)
}

const fn timeout_ms(description: &'static str) -> Input {
    input("timeout_ms", description, Kind::Number)
}

const TARGET: Input = required(
    "target",
    "Live agent name, or the pane id hosting the agent.",
    Kind::Str,
);
const LINES: Input = option("lines", "Maximum number of lines to return.", Kind::Number);
const SOURCE: Input = option(
    "source",
    "Read source: visible, recent (default), recent-unwrapped (best for logs), or detection.",
    Kind::Enum(SOURCES),
);
const WORKSPACE: Input = option("workspace", "Restrict to this workspace id.", Kind::Str);
const DIRECTION: Input = option(
    "direction",
    "Split direction (default right).",
    Kind::Enum(DIRECTIONS),
);
const NO_INJECT: Input = option(
    "no_inject",
    "Store in the inbox only; never inject.",
    Kind::Bool,
);
const INTERRUPT: Input = option(
    "interrupt",
    "Inject now even while the recipient works (except into blocked agents).",
    Kind::Bool,
);

const fn tool(
    name: &'static str,
    description: &'static str,
    inputs: &'static [&'static Input],
) -> Tool {
    Tool {
        name,
        description,
        inputs,
        long_running: false,
        delivers_messages: false,
    }
}

/// A tool that may block until an agent settles.
const fn long_running(mut tool: Tool) -> Tool {
    tool.long_running = true;
    tool
}

/// A tool whose text goes to other agents.
const fn delivers(mut tool: Tool) -> Tool {
    tool.delivers_messages = true;
    tool
}

pub(crate) static TOOLS: &[Tool] = &[
    tool(
        "orbix_status",
        "Show client and server status as the `orbix status --json` envelope.",
        &[],
    ),
    tool(
        "orbix_workspace_list",
        "List workspaces (`orbix workspace list` JSON).",
        &[],
    ),
    tool(
        "orbix_tab_list",
        "List the tabs of a workspace (`orbix tab list` JSON).",
        &[&WORKSPACE],
    ),
    tool(
        "orbix_pane_list",
        "List panes with their workspace, tab, focus, cwd and agent (`orbix pane list` JSON).",
        &[&WORKSPACE],
    ),
    tool(
        "orbix_pane_read",
        "Read a pane's terminal output as text. Prefer source recent-unwrapped for logs and transcripts.",
        &[
            &required("pane", "Pane id, for example w1:p2.", Kind::Str),
            &LINES,
            &SOURCE,
        ],
    ),
    tool(
        "orbix_pane_split",
        "Split a pane and return the new pane as JSON: beside pane, else the calling pane (ORBIX_PANE_ID), else the focused pane. The new pane never takes focus.",
        &[
            &option("pane", "Split beside this pane id instead of the calling or focused pane.", Kind::Str),
            &DIRECTION,
            &option("cwd", "Working directory of the new pane.", Kind::Str),
            &option("no_focus", "Accepted for symmetry; focus never moves.", Kind::Bool),
        ],
    ),
    tool(
        "orbix_pane_run",
        "Type a command plus Enter into a pane. Success acknowledges submission, not completion; follow with orbix_pane_read.",
        &[
            &required("pane", "Pane id.", Kind::Str),
            &required("command", "Command line to submit.", Kind::Str),
        ],
    ),
    tool(
        "orbix_agent_kinds",
        "List supported agent kinds with their executable and model flag (`orbix agent kinds --json`).",
        &[],
    ),
    tool(
        "orbix_agent_list",
        "List live agents with name, kind, status, team and pane (`orbix agent list` JSON).",
        &[],
    ),
    tool(
        "orbix_agent_get",
        "Show one agent by name, or by the pane id hosting it.",
        &[&TARGET],
    ),
    tool(
        "orbix_agent_read",
        "Read an agent's terminal output as text. Prefer source recent-unwrapped for logs and transcripts.",
        &[&TARGET, &LINES, &SOURCE],
    ),
    long_running(Tool {
        name: "orbix_agent_wait",
        description: "Wait until an agent reaches a state: by default the settled states idle, done or blocked; until lists exact states instead. blocked means an approval or question dialog needs the human.",
        inputs: &[
            &TARGET,
            &input(
                "until",
                "Exact states to wait for instead of the settled default.",
                Kind::EnumList(STATUSES),
            ),
            &timeout_ms(WAIT_TIMEOUT),
        ],
        ..tool("", "", &[])
    }),
    long_running(Tool {
        name: "orbix_agent_prompt",
        description: "Submit a prompt to an agent. wait: require observed working or blocked activity within 5 s of submission (else agent_prompt_stalled), then wait for the next settled idle, done or blocked. A blocked agent rejects the prompt with agent_blocked before any input is sent.",
        inputs: &[
            &TARGET,
            &required("text", "Prompt text.", Kind::Str),
            &option("wait", "Wait for the agent to settle after submission.", Kind::Bool),
            &input(
                "until",
                "Exact states to wait for instead of the settled default (requires wait).",
                Kind::EnumList(STATUSES),
            ),
            &timeout_ms(WAIT_TIMEOUT),
        ],
        ..tool("", "", &[])
    }),
    Tool {
        name: "orbix_agent_spawn",
        description: "Split a pane, start a named agent in it, optionally tag a team and submit a prompt. Returns once the agent is ready for input; with wait, after the prompt settles. The new pane never takes focus. tab and pane are mutually exclusive.",
        inputs: &[
            &required("name", "Unique agent name matching [a-z][a-z0-9_-]{0,31}.", Kind::Str),
            &required("kind", "Agent kind such as codex, claude or pi (see orbix_agent_kinds).", Kind::Str),
            &option("model", "Value for the kind's native model flag.", Kind::Str),
            &option("cwd", "Working directory of the new pane (default: the split pane's).", Kind::Str),
            &DIRECTION,
            &option("tab", "Split the focused pane of this tab id.", Kind::Str),
            &option("pane", "Split beside this pane id instead of the calling pane.", Kind::Str),
            &option("team", "Tag the started agent with this team.", Kind::Str),
            &option("prompt", "Submit this prompt once the agent is ready.", Kind::Str),
            &option("wait", "Also wait for the prompt to settle (requires prompt).", Kind::Bool),
            &timeout_ms(
                "Startup readiness timeout in milliseconds (>3000, <=300000, default 30000). With wait the whole call is bounded by 10 minutes.",
            ),
            &input(
                "args",
                "Native arguments passed to the agent executable.",
                Kind::StrList,
            ),
        ],
        long_running: true,
        delivers_messages: false,
    },
    delivers(long_running(Tool {
        name: "orbix_agent_send",
        description: "Send a message from the caller (the agent in ORBIX_PANE_ID, else user) to an agent name, an agent's pane id, or user. wait blocks until the message is injected and the recipient next settles; it cannot combine with team or no_inject.",
        inputs: &[
            &required("to", "Recipient: agent name, pane id hosting an agent, or user.", Kind::Str),
            &required("text", "Message body.", Kind::Str),
            &option("team", "to is a team name: every live member except the sender gets a copy.", Kind::Bool),
            &NO_INJECT,
            &INTERRUPT,
            &option("wait", "Block until the message is injected and the recipient next settles.", Kind::Bool),
            &timeout_ms(WAIT_TIMEOUT),
        ],
        ..tool("", "", &[])
    })),
    long_running(Tool {
        name: "orbix_agent_inbox",
        description: "Read the inbox of the caller identity (the agent in ORBIX_PANE_ID, else user), newest last. Default: unread messages, marked read. all: every message, read state unchanged. wait: block until a message exists.",
        inputs: &[
            &option("all", "Return read and unread messages without changing read state.", Kind::Bool),
            &option("wait", "Block until a message exists.", Kind::Bool),
            &timeout_ms(WAIT_TIMEOUT),
        ],
        ..tool("", "", &[])
    }),
    delivers(tool(
        "orbix_agent_broadcast",
        "Send a message to every live agent, or one team, except the sender; one result per recipient.",
        &[
            &required("text", "Message body.", Kind::Str),
            &option("team", "Only agents tagged with this team.", Kind::Str),
            &NO_INJECT,
            &INTERRUPT,
        ],
    )),
    tool(
        "orbix_agent_tag",
        "Tag an agent with a team for team sends, or clear its tag. Exactly one of team or clear.",
        &[
            &TARGET,
            &option("team", "Team tag; names use the agent-name grammar.", Kind::Str),
            &option("clear", "Remove the tag instead.", Kind::Bool),
        ],
    ),
    long_running(Tool {
        name: "orbix_orchestrate_run",
        description: "Run a declarative plan: spawn every worker, send each its task, and collect the replies. Workers spawn beside the calling pane (ORBIX_PANE_ID) without taking focus; a worker with worktree gets its own workspace instead. Without no_wait the call blocks until every worker settles; when the call is cut the run itself keeps going, so poll orbix_orchestrate_status.",
        inputs: &[
            &required(
                "plan",
                "Plan object: {team?, layout?: auto|right|down, wait?: bool, timeout?: ms, workers: [{name, kind, task, model?, cwd?, args?, worktree?}]}.",
                Kind::Object,
            ),
            &option("no_wait", "Return the run immediately instead of waiting for the workers to settle.", Kind::Bool),
            &timeout_ms(
                "Bound readiness and settling; overrides the plan's timeout. Without it the call is bounded by 10 minutes.",
            ),
        ],
        ..tool("", "", &[])
    }),
    tool(
        "orbix_orchestrate_status",
        "Show a run, its workers' live status, and the report once it finished.",
        &[&required("run_id", "Run id returned by orbix_orchestrate_run.", Kind::Str)],
    ),
    tool(
        "orbix_orchestrate_stop",
        "Stop a run, closing only the panes it created.",
        &[&required("run_id", "Run id.", Kind::Str)],
    ),
];

/// The tool with this name.
#[cfg(test)]
pub(crate) fn find(name: &str) -> Option<&'static Tool> {
    TOOLS.iter().find(|tool| tool.name == name)
}

/// The `tools/list` payload.
pub(crate) fn list() -> Value {
    let tools: Vec<Value> = TOOLS.iter().map(|tool| tool.schema()).collect();
    json!({ "tools": tools })
}

impl Tool {
    fn schema(&self) -> Value {
        let mut properties = Map::new();
        for input in self.inputs {
            properties.insert(input.name.to_owned(), input.schema());
        }
        let mut schema = json!({ "type": "object", "properties": properties });
        let required: Vec<&str> = self
            .inputs
            .iter()
            .filter(|input| input.required)
            .map(|input| input.name)
            .collect();
        if !required.is_empty() {
            schema["required"] = json!(required);
        }
        json!({
            "name": self.name,
            "description": self.notes(),
            "inputSchema": schema,
        })
    }

    /// The description plus the rules that matter for every caller of this tool.
    fn notes(&self) -> String {
        let mut notes = Vec::new();
        if self.delivers_messages {
            notes.push(DELIVERY);
        }
        if self.long_running {
            notes.push(QUEUE);
        }
        if notes.is_empty() {
            self.description.to_owned()
        } else {
            format!("{} {}", self.description, notes.join(" "))
        }
    }
}

impl Input {
    fn schema(&self) -> Value {
        let mut schema = match self.kind {
            Kind::Str => json!({ "type": "string" }),
            Kind::Bool => json!({ "type": "boolean" }),
            Kind::Number => json!({ "type": "integer", "minimum": 1 }),
            Kind::Enum(values) => json!({ "type": "string", "enum": values }),
            Kind::EnumList(values) => {
                json!({ "type": "array", "items": { "type": "string", "enum": values } })
            }
            Kind::StrList => json!({ "type": "array", "items": { "type": "string" } }),
            Kind::Object => json!({ "type": "object" }),
        };
        schema["description"] = json!(self.description);
        schema
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tools_list_has_the_golden_shape() {
        let names: Vec<&str> = TOOLS.iter().map(|tool| tool.name).collect();
        assert_eq!(
            names,
            [
                "orbix_status",
                "orbix_workspace_list",
                "orbix_tab_list",
                "orbix_pane_list",
                "orbix_pane_read",
                "orbix_pane_split",
                "orbix_pane_run",
                "orbix_agent_kinds",
                "orbix_agent_list",
                "orbix_agent_get",
                "orbix_agent_read",
                "orbix_agent_wait",
                "orbix_agent_prompt",
                "orbix_agent_spawn",
                "orbix_agent_send",
                "orbix_agent_inbox",
                "orbix_agent_broadcast",
                "orbix_agent_tag",
                "orbix_orchestrate_run",
                "orbix_orchestrate_status",
                "orbix_orchestrate_stop",
            ]
        );
        for tool in TOOLS {
            assert!(tool.name.starts_with("orbix_"), "{}", tool.name);
            assert!(!tool.description.is_empty());
            let schema = &tool.schema()["inputSchema"];
            assert_eq!(schema["type"], "object", "{}", tool.name);
            assert!(schema["properties"].is_object());
            for required in schema["required"].as_array().into_iter().flatten() {
                assert!(schema["properties"]
                    .get(required.as_str().unwrap())
                    .is_some());
            }
        }
        assert_eq!(list()["tools"].as_array().unwrap().len(), TOOLS.len());
    }

    #[test]
    fn tools_list_goldens() {
        assert_eq!(
            find("orbix_agent_send").unwrap().schema(),
            json!({
                "name": "orbix_agent_send",
                "description": format!("{} {DELIVERY} {QUEUE}", find("orbix_agent_send").unwrap().description),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "interrupt": {"type": "boolean", "description": "Inject now even while the recipient works (except into blocked agents)."},
                        "no_inject": {"type": "boolean", "description": "Store in the inbox only; never inject."},
                        "team": {"type": "boolean", "description": "to is a team name: every live member except the sender gets a copy."},
                        "text": {"type": "string", "description": "Message body."},
                        "timeout_ms": {"type": "integer", "minimum": 1, "description": WAIT_TIMEOUT},
                        "to": {"type": "string", "description": "Recipient: agent name, pane id hosting an agent, or user."},
                        "wait": {"type": "boolean", "description": "Block until the message is injected and the recipient next settles."}
                    },
                    "required": ["to", "text"]
                }
            })
        );
        assert_eq!(
            find("orbix_agent_wait").unwrap().schema()["inputSchema"],
            json!({
                "type": "object",
                "properties": {
                    "target": {"type": "string", "description": "Live agent name, or the pane id hosting the agent."},
                    "until": {"type": "array", "items": {"type": "string", "enum": STATUSES}, "description": "Exact states to wait for instead of the settled default."},
                    "timeout_ms": {"type": "integer", "minimum": 1, "description": WAIT_TIMEOUT}
                },
                "required": ["target"]
            })
        );
        assert_eq!(
            find("orbix_status").unwrap().schema()["inputSchema"],
            json!({"type": "object", "properties": {}})
        );
        assert_eq!(
            find("orbix_agent_spawn").unwrap().schema()["inputSchema"]["required"],
            json!(["name", "kind"])
        );
        assert_eq!(
            find("orbix_orchestrate_run").unwrap().schema()["inputSchema"]["properties"]["plan"],
            json!({"type": "object", "description": "Plan object: {team?, layout?: auto|right|down, wait?: bool, timeout?: ms, workers: [{name, kind, task, model?, cwd?, args?, worktree?}]}."})
        );
    }

    #[test]
    fn descriptions_carry_the_delivery_queueing_and_limit_rules() {
        let has = |name: &str, note: &str| {
            find(name).unwrap().schema()["description"]
                .as_str()
                .unwrap()
                .contains(note)
        };
        for name in ["orbix_agent_send", "orbix_agent_broadcast"] {
            assert!(has(name, "Never injected into a blocked agent"), "{name}");
        }
        for name in [
            "orbix_agent_wait",
            "orbix_agent_prompt",
            "orbix_agent_spawn",
            "orbix_agent_send",
            "orbix_agent_inbox",
            "orbix_orchestrate_run",
        ] {
            assert!(has(name, QUEUE), "{name}");
        }
        for name in [
            "orbix_status",
            "orbix_agent_get",
            "orbix_agent_broadcast",
            "orbix_pane_run",
            "orbix_orchestrate_status",
        ] {
            assert!(!has(name, QUEUE), "{name}");
        }
        assert!(has(
            "orbix_agent_wait",
            "settled states idle, done or blocked"
        ));
        assert!(has(
            "orbix_orchestrate_run",
            "poll orbix_orchestrate_status"
        ));
        let spawn_timeout = &find("orbix_agent_spawn").unwrap().schema()["inputSchema"]
            ["properties"]["timeout_ms"]["description"];
        assert_eq!(
            spawn_timeout,
            "Startup readiness timeout in milliseconds (>3000, <=300000, default 30000). With wait the whole call is bounded by 10 minutes."
        );
    }
}
