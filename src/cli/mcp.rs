//! `orbix mcp`: expose the Orbix CLI as MCP tools over stdio.

mod protocol;
mod runner;
mod serve;
mod tools;

use clap::Command;

pub(super) fn command() -> Command {
    Command::new("mcp")
        .about("Serve Orbix tools to MCP clients over stdio")
        .after_help(concat!(
            "Speaks JSON-RPC 2.0 (the MCP stdio transport): one message per line on stdin and\n",
            "stdout, nothing else on stdout. Register it with an MCP client as `orbix mcp`.\n",
            "Every tool runs this binary's CLI against the session selected by ORBIX_SESSION and\n",
            "ORBIX_SOCKET_PATH. Start it inside an Orbix pane (ORBIX_PANE_ID) so messages carry the\n",
            "caller identity, or as `orbix --machine <label> mcp` to drive a saved machine.\n",
            "Tool calls run one at a time; ping and cancellation stay responsive.\n",
            "Closing stdin stops the running tool call and exits 0; so do SIGTERM and SIGINT.",
        ))
}

pub(super) fn run_mcp_command(args: &[String]) -> std::io::Result<i32> {
    if !args.is_empty() {
        eprintln!("usage: orbix mcp");
        return Ok(2);
    }
    serve::serve()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_rejects_arguments_like_every_other_group() {
        for args in [
            vec!["--version".to_owned()],
            vec!["-V".to_owned()],
            vec!["serve".to_owned()],
        ] {
            assert_eq!(run_mcp_command(&args).unwrap(), 2, "{args:?}");
        }
    }

    #[test]
    fn mcp_help_explains_the_transport() {
        let mut help = Vec::new();
        command()
            .bin_name("orbix mcp")
            .write_long_help(&mut help)
            .unwrap();
        let help = String::from_utf8(help).unwrap();
        assert!(help.contains("Usage: orbix mcp"), "{help}");
        assert!(help.contains("one message per line"), "{help}");
        assert!(help.contains("orbix --machine <label> mcp"), "{help}");
    }
}
