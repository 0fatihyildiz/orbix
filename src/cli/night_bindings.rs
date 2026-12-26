use clap::{Arg, ArgAction, Command};

use super::super::AGENT_HELP_FOOTER;

fn flag(name: &'static str) -> Arg {
    Arg::new(name).long(name).action(ArgAction::SetTrue)
}

fn json_flag() -> Arg {
    flag("json").help("Print JSON")
}

fn option(name: &'static str, value_name: &'static str) -> Arg {
    Arg::new(name)
        .long(name)
        .value_name(value_name)
        .action(ArgAction::Set)
}

pub(crate) fn command() -> Command {
    Command::new("night")
        .about("Spend leftover agent budget on your own ideas while you sleep")
        .subcommand(
            Command::new("status")
                .about("Show installed agents and how much budget each has left")
                .arg(json_flag()),
        )
        .subcommand(
            Command::new("ideas")
                .about("List the ideas mined from your notes, sessions, and repositories, ranked")
                .arg(json_flag())
                .arg(option("limit", "N").help("Most ideas to list (default 25)")),
        )
        .subcommand(
            Command::new("pin")
                .about("Queue a task for the next night")
                .arg(
                    Arg::new("text")
                        .value_name("TEXT")
                        .required(true)
                        .num_args(1..)
                        .help("The task to run before any mined idea"),
                )
                .arg(
                    option("repo", "DIR")
                        .help("Make it a fix in this git repository, on a branch of its own"),
                ),
        )
        .subcommand(
            Command::new("queue")
                .about("List the tasks pinned for the next night")
                .arg(json_flag()),
        )
        .subcommand(
            Command::new("run")
                .about("Run the night: mine ideas, pick work, run every agent until its limit or your wake time")
                .arg(
                    Arg::new("prompt")
                        .value_name("PROMPT")
                        .help("Something to do first"),
                )
                .arg(
                    option("until", "HH:MM|DURATION")
                        .help("Wake time, HH:MM, or a duration like 6h (default 07:30 or night.wake)"),
                )
                .arg(option("max-tasks", "N").help("Most tasks to take on (default 6)"))
                .arg(option("run-duration", "DURATION").help("Run for a span, like 90m or 6h, instead of --until"))
                .arg(option("out", "DIR").help("Where this night's folder goes (default ~/orbix/night)"))
                .arg(
                    option("agent", "NAME")
                        .action(ArgAction::Append)
                        .help("Only these agents; repeat the flag for several"),
                )
                .arg(json_flag().help("Print the night's summary as JSON")),
        )
        .subcommand(
            Command::new("report")
                .about("Print the morning report of the latest night, or of a night folder or date")
                .arg(Arg::new("night").value_name("NIGHT"))
                .arg(json_flag()),
        )
        .subcommand(
            Command::new("replay")
                .about("Play a night back from its events, as a condensed list")
                .arg(Arg::new("night").value_name("NIGHT"))
                .arg(json_flag()),
        )
        .subcommand(
            Command::new("serve")
                .about("Serve status, ideas, tonight's events, and the report on 127.0.0.1")
                .arg(option("port", "N").help("Port on 127.0.0.1 (default 7317; 0 picks a free one)")),
        )
        .subcommand(
            Command::new("schedule")
                .about("Run the night every day at a set time")
                .arg(
                    Arg::new("at")
                        .long("at")
                        .value_name("HH:MM")
                        .required(true)
                        .help("Start time, 24-hour"),
                )
                .arg(option("until", "HH:MM").help("Wake time (default 07:30)")),
        )
        .subcommand(Command::new("unschedule").about("Remove the nightly schedule"))
        .after_help(AGENT_HELP_FOOTER)
}
