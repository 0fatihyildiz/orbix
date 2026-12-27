use crate::api::describe::{self, MethodDescription, MethodListing};
use crate::api::schema::{EmptyParams, Method, Request};

const DESCRIBE_USAGE: &str = "usage: orbix api describe [<method>] [--json]";
const COMMON_ERROR_NOTE: &str = "every method can also fail with";

pub(super) fn run_api_command(args: &[String]) -> std::io::Result<i32> {
    let Some(subcommand) = args.first().map(String::as_str) else {
        print_api_help();
        return Ok(2);
    };

    match subcommand {
        "schema" => api_schema(&args[1..]),
        "describe" => api_describe(&args[1..]),
        "snapshot" => api_snapshot(&args[1..]),
        "help" | "--help" | "-h" => {
            print_api_help();
            Ok(0)
        }
        _ => {
            print_api_help();
            Ok(2)
        }
    }
}

fn api_schema(args: &[String]) -> std::io::Result<i32> {
    match args {
        [] => {
            print!("{}", schema_summary_text()?);
        }
        [flag] if flag == "--json" => {
            print!("{}", crate::api::schema_document_json());
        }
        [flag, path] if flag == "--output" => {
            write_schema_file(std::path::Path::new(path))?;
            println!("wrote API schema to {path}");
        }
        [flag] if flag == "--output" => {
            eprintln!("missing value for --output");
            return Ok(2);
        }
        [flag] if matches!(flag.as_str(), "help" | "--help" | "-h") => {
            print_api_schema_help();
        }
        [other] if other.starts_with('-') => {
            eprintln!("unknown option: {other}");
            return Ok(2);
        }
        _ => {
            print_api_schema_help();
            return Ok(2);
        }
    }
    Ok(0)
}

/// `orbix api describe [<method>] [--json]`: the contract without a server.
/// Without a method it lists every method with its grant and audit flag; with
/// one it prints that method's summary, required params, schemas, and errors.
fn api_describe(args: &[String]) -> std::io::Result<i32> {
    let mut method: Option<&str> = None;
    let mut json = false;
    for arg in args {
        match arg.as_str() {
            "--json" => json = true,
            "help" if method.is_none() => {
                eprintln!("{DESCRIBE_USAGE}");
                return Ok(0);
            }
            other if other.starts_with('-') => {
                eprintln!("unknown option: {other}");
                eprintln!("{DESCRIBE_USAGE}");
                return Ok(2);
            }
            _ if method.is_none() => method = Some(arg),
            _ => {
                eprintln!("{DESCRIBE_USAGE}");
                return Ok(2);
            }
        }
    }
    let Some(method) = method else {
        return print_method_list(json);
    };
    let Some(method) = describe::method_named(method) else {
        return print_unknown_method(method);
    };
    let schema = describe::schema_document().map_err(std::io::Error::other)?;
    let description = describe::describe(&schema, &method).map_err(std::io::Error::other)?;
    print_method_description(&description, json)
}

fn print_unknown_method(name: &str) -> std::io::Result<i32> {
    eprintln!(
        "{}",
        serde_json::to_string(&describe::unknown_method("cli:api:describe", name))?
    );
    Ok(2)
}

fn print_method_list(json: bool) -> std::io::Result<i32> {
    let listing = describe::list();
    if json {
        println!("{}", serde_json::to_string(&listing)?);
        return Ok(0);
    }
    println!("{:<34} {:<12} {:<8} summary", "method", "grant", "audited");
    for MethodListing {
        method,
        summary,
        grant,
        audited,
    } in &listing
    {
        println!(
            "{:<34} {:<12} {:<8} {}",
            method,
            grant,
            if *audited { "yes" } else { "no" },
            summary
        );
    }
    println!();
    println!("Use `orbix api describe <method>` for one method's schemas and errors.");
    println!(
        "{COMMON_ERROR_NOTE}: {}.",
        describe::COMMON_ERRORS.join(", ")
    );
    Ok(0)
}

fn print_method_description(description: &MethodDescription, json: bool) -> std::io::Result<i32> {
    if json {
        println!("{}", serde_json::to_string(description)?);
        return Ok(0);
    }
    println!("{}", description.method);
    println!("  {}", description.summary);
    println!("  grant: {}", description.grant);
    println!(
        "  audited: {}",
        if description.audited { "yes" } else { "no" }
    );
    println!(
        "  required params: {}",
        if description.required.is_empty() {
            "none".to_string()
        } else {
            description.required.join(", ")
        }
    );
    println!("  errors: {}", description.errors.join(", "));
    println!(
        "{COMMON_ERROR_NOTE}: {}.",
        describe::COMMON_ERRORS.join(", ")
    );
    println!();
    println!("request params:");
    println!("{}", serde_json::to_string_pretty(&description.params)?);
    println!();
    println!("success result:");
    println!("{}", serde_json::to_string_pretty(&description.result)?);
    println!();
    println!("error:");
    println!("{}", serde_json::to_string_pretty(&description.error)?);
    Ok(0)
}

fn api_snapshot(args: &[String]) -> std::io::Result<i32> {
    if !args.is_empty() {
        eprintln!("usage: orbix api snapshot");
        return Ok(2);
    }

    super::print_response(&super::send_request(&Request {
        id: "cli:api:snapshot".into(),
        method: Method::SessionSnapshot(EmptyParams::default()),
    })?)
}

fn write_schema_file(path: &std::path::Path) -> std::io::Result<()> {
    std::fs::write(path, crate::api::schema_document_json())
}

fn schema_summary_text() -> std::io::Result<String> {
    let value: serde_json::Value = serde_json::from_str(crate::api::schema_document_json())?;
    let protocol = value
        .get("protocol")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| std::io::Error::other("API schema is missing protocol"))?;
    let schema_version = value
        .get("schema_version")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| std::io::Error::other("API schema is missing schema_version"))?;
    let mut schemas: Vec<&str> = value
        .get("schemas")
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| std::io::Error::other("API schema is missing schemas"))?
        .keys()
        .map(String::as_str)
        .collect();
    schemas.sort();

    Ok(format!(
        "Orbix API schema\nprotocol: {}\nschema_version: {}\nschemas: {}\n\nUse `orbix api schema --json` to print the full schema.\nUse `orbix api schema --output PATH` to write it to a file.\nUse `orbix api describe` to list every method with its grant.\n",
        protocol,
        schema_version,
        schemas.join(", ")
    ))
}

fn print_api_help() {
    eprintln!("orbix api commands:");
    eprintln!("  orbix api snapshot");
    eprintln!("  orbix api describe [<method>] [--json]");
    eprintln!("  orbix api schema [--json | --output PATH]");
}

fn print_api_schema_help() {
    eprintln!("usage: orbix api schema [--json | --output PATH]");
}

#[cfg(test)]
mod tests {
    #[test]
    fn schema_summary_text_stays_human_sized() {
        let text = super::schema_summary_text().unwrap();
        assert!(text.contains("Orbix API schema"));
        assert!(text.contains("Use `orbix api schema --json`"));
        assert!(text.len() < 450);
    }

    #[test]
    fn describe_resolves_every_listed_method_from_the_published_schema() {
        let schema = super::describe::schema_document().unwrap();
        let listing = super::describe::list();
        assert_eq!(listing.len(), crate::api::schema::Method::OPERATIONS.len());
        assert!(listing
            .windows(2)
            .all(|pair| pair[0].method < pair[1].method));
        for entry in &listing {
            let method = super::describe::method_named(entry.method)
                .unwrap_or_else(|| panic!("no method {}", entry.method));
            let description = super::describe::describe(&schema, &method)
                .unwrap_or_else(|error| panic!("{}: {error}", entry.method));
            // The inlined schemas must not point outside themselves.
            let text = format!(
                "{}{}{}",
                description.params, description.result, description.error
            );
            assert!(!text.contains("/schemas/"), "{}: {text}", entry.method);
            assert!(text.contains("$defs") || entry.method == "ping");
            assert!(!description.summary.is_empty());
            assert!(description.errors.iter().all(|code| !code.is_empty()));
        }
    }

    #[test]
    fn describe_inlines_transitive_definitions() {
        let schema = super::describe::schema_document().unwrap();
        let send = super::describe::describe(
            &schema,
            &super::describe::method_named("agent.send").unwrap(),
        )
        .unwrap();
        assert_eq!(send.required, ["to", "text"]);
        assert_eq!(send.params["$ref"], "#/$defs/AgentSendParams");
        assert!(send.params["$defs"]["AgentSendParams"]["required"]
            .as_array()
            .is_some_and(|required| required.contains(&serde_json::json!("to"))));
        // Direct references and references inside them are both inlined.
        let defs = send.result["$defs"].as_object().unwrap();
        assert_eq!(defs["AgentMessage"]["properties"]["id"]["type"], "string");
        assert_eq!(
            defs["AgentInfo"]["properties"]["grants"]["$ref"],
            "#/$defs/Grants"
        );
        assert!(defs.contains_key("Grants") && defs.contains_key("AgentStatus"));
        assert!(!send.result.to_string().contains("/schemas/"));
        assert_eq!(send.errors[0], "empty_agent_message");
        assert_eq!(send.grant, "write");
        assert!(send.audited);
    }
}
