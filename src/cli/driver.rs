//! `orbix driver run --kind KIND --tier acp|native [--model MODEL] [--resume ID]
//! [--cwd PATH] [-- AGENT_ARG...]`: the in-pane bridge of a structured driver.
//!
//! The server starts it with the launch line it types into an agent's pane
//! (`agent start|spawn --driver auto|acp|native`); a person rarely runs it by
//! hand. It needs the server's injections in the environment
//! (`ORBIX_DRIVER_SOCKET`, `ORBIX_DRIVER_SERVER_PID`, `ORBIX_PANE_ID`) and
//! exits 2 without them.

use crate::driver::{BridgeOptions, DriverTier};

const USAGE: &str = "usage: orbix driver run --kind KIND --tier acp|native [--model MODEL] [--resume ID] [--cwd PATH] [-- AGENT_ARG...]";
const HELP: &str =
    "Run the bridge of a structured driver inside a pane: speak ACP or the kind's own\n\
protocol to the agent, render the transcript to the pane, and take prompts,\n\
permission answers, and interrupts from the server over ORBIX_DRIVER_SOCKET.\n\
The server starts this with `orbix agent start|spawn --driver auto|acp|native`.";

pub(super) fn run_driver_command(args: &[String]) -> std::io::Result<i32> {
    let Some(action) = args.first().map(String::as_str) else {
        eprintln!("{USAGE}");
        return Ok(2);
    };
    if matches!(action, "help" | "--help" | "-h") {
        eprintln!("{USAGE}");
        eprintln!();
        eprintln!("{HELP}");
        return if args.len() == 1 { Ok(0) } else { Ok(2) };
    }
    if action != "run" {
        eprintln!("{USAGE}");
        return Ok(2);
    }
    let options = match BridgeOptions::parse(&args[1..]) {
        Ok(options) => options,
        Err(message) => {
            eprintln!("orbix driver run: {message}");
            eprintln!("{USAGE}");
            return Ok(2);
        }
    };
    #[cfg(unix)]
    {
        Ok(crate::driver::bridge::run(options))
    }
    #[cfg(not(unix))]
    {
        let _ = options;
        eprintln!("orbix driver: structured drivers need a Unix socket control channel; this platform has none");
        Ok(2)
    }
}

impl BridgeOptions {
    /// The arguments of `orbix driver run` after `run`; pub(crate) so the
    /// resume line a saved driver pane types can be checked against it.
    pub(crate) fn parse(args: &[String]) -> Result<Self, String> {
        let mut kind = None;
        let mut tier = None;
        let mut model = None;
        let mut session = None;
        let mut cwd = None;
        let mut rest = None;
        let mut index = 0;
        while let Some(arg) = args.get(index) {
            if arg == "--" {
                rest = Some(&args[index + 1..]);
                break;
            }
            let Some((flag, value)) = arg.split_once('=') else {
                let value = args
                    .get(index + 1)
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| format!("{arg} needs a value"))?;
                match arg.as_str() {
                    "--kind" => kind = Some(value.clone()),
                    "--tier" => tier = Some(value.clone()),
                    "--model" => model = Some(value.clone()),
                    "--resume" => session = Some(value.clone()),
                    "--cwd" => cwd = Some(value.clone()),
                    _ => return Err(format!("unknown argument {arg}")),
                }
                index += 2;
                continue;
            };
            let value = value.to_owned();
            match flag {
                "--kind" => kind = Some(value),
                "--tier" => tier = Some(value),
                "--model" => model = Some(value),
                "--resume" => session = Some(value),
                "--cwd" => cwd = Some(value),
                _ => return Err(format!("unknown argument {flag}")),
            }
            index += 1;
        }
        let kind = kind.ok_or("--kind is required")?;
        let kind = crate::detect::parse_agent_label(&kind)
            .ok_or_else(|| format!("unsupported agent kind {kind}"))?;
        let tier = tier.ok_or("--tier is required")?;
        let tier = match tier.as_str() {
            "acp" => DriverTier::Acp,
            "native" => DriverTier::Native,
            other => return Err(format!("--tier must be acp or native, not {other}")),
        };
        for (what, value) in [("--model", &model), ("--resume", &session), ("--cwd", &cwd)] {
            if value
                .as_deref()
                .is_some_and(|value| value.is_empty() || value.chars().any(char::is_control))
            {
                return Err(format!(
                    "{what} must not be empty or contain control characters"
                ));
            }
        }
        let args = rest.unwrap_or(&[]).to_vec();
        if args.iter().any(|arg| arg.chars().any(char::is_control)) {
            return Err("adapter arguments must not contain control characters".into());
        }
        Ok(Self {
            kind,
            tier,
            model,
            session,
            cwd: cwd.map(std::path::PathBuf::from),
            args,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::detect::Agent;

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|part| (*part).to_string()).collect()
    }

    #[test]
    fn parses_kind_tier_and_the_optional_flags() {
        let options = BridgeOptions::parse(&argv(&[
            "--kind",
            "claude",
            "--tier",
            "native",
            "--model=sonnet",
            "--resume",
            "s-1",
            "--cwd=/work",
            "--",
            "--allowedTools",
            "Read",
        ]))
        .unwrap();
        assert_eq!(options.kind, Agent::Claude);
        assert_eq!(options.tier, DriverTier::Native);
        assert_eq!(options.model.as_deref(), Some("sonnet"));
        assert_eq!(options.session.as_deref(), Some("s-1"));
        assert_eq!(options.cwd.as_deref(), Some(std::path::Path::new("/work")));
        assert_eq!(options.args, argv(&["--allowedTools", "Read"]));
    }

    #[test]
    fn refuses_missing_or_malformed_arguments() {
        assert!(BridgeOptions::parse(&argv(&["--tier", "acp"])).is_err());
        assert!(BridgeOptions::parse(&argv(&["--kind", "pi", "--tier", "acp"])).is_ok());
        assert!(BridgeOptions::parse(&argv(&["--kind", "nope", "--tier", "acp"])).is_err());
        assert!(BridgeOptions::parse(&argv(&["--kind", "pi", "--tier", "pty"])).is_err());
        assert!(
            BridgeOptions::parse(&argv(&["--kind", "pi", "--tier", "acp", "--bogus"])).is_err()
        );
        assert!(
            BridgeOptions::parse(&argv(&["--kind", "pi", "--tier", "acp", "--model"])).is_err()
        );
        assert!(BridgeOptions::parse(&argv(&[
            "--kind", "pi", "--tier", "acp", "--resume", "bad\nid"
        ]))
        .is_err());
    }
}
