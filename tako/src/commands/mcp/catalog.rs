use crate::cli::Cli;
use crate::command_policy::{self, CommandPolicy};
use clap::{ArgAction, Command, CommandFactory};
use rmcp::model::{Tool, ToolAnnotations};
use serde_json::{Map, Value, json};
use std::{any::TypeId, collections::BTreeMap};

#[derive(Clone)]
pub(super) struct CommandTool {
    pub tool: Tool,
    pub path: Vec<String>,
    command: Command,
    policy: &'static CommandPolicy,
}

const SKIP: &[&str] = &[
    "help",
    "version",
    "ci",
    "json",
    "verbose",
    "project_file",
    "background",
];

pub(super) fn catalog() -> BTreeMap<String, CommandTool> {
    let mut cli = Cli::command();
    cli.build();
    let mut tools = BTreeMap::new();
    for command in cli
        .get_subcommands()
        .filter(|cmd| !cmd.is_hide_set() && cmd.get_name() != "help")
    {
        visit(command, vec![command.get_name().to_string()], &mut tools);
    }
    tools
}

fn visit(command: &Command, path: Vec<String>, tools: &mut BTreeMap<String, CommandTool>) {
    let names: Vec<_> = path.iter().map(String::as_str).collect();
    if let Some(policy) = command_policy::for_path(&names)
        && policy.is_mcp_exposed()
    {
        let name = format!("tako_{}", path.join("_").replace('-', "_"));
        let read_only = policy.is_read_only();
        let destructive = policy.mcp_destructive();
        let description = format!(
            "{}\nUses the configured Tako project and CLI credentials. {}{}",
            command
                .get_about()
                .map(ToString::to_string)
                .unwrap_or_default(),
            if read_only {
                "Read-only inspection."
            } else {
                "May change local or remote state. Establish user authorization before use; yes skips CLI confirmation."
            },
            if path == ["dev"] {
                " Starts development and returns at readiness, leaving the app running. Use tako_dev_stop to stop it."
            } else if path == ["run"] {
                " Executes local code with app secrets; does not execute on deployment servers."
            } else {
                ""
            }
        );
        let tool = Tool::new(name.clone(), description, schema(command, policy)).with_annotations(
            ToolAnnotations::new()
                .read_only(read_only)
                .destructive(destructive)
                .open_world(true),
        );
        tools.insert(
            name,
            CommandTool {
                tool,
                path: path.clone(),
                command: command.clone(),
                policy,
            },
        );
    }
    for child in command
        .get_subcommands()
        .filter(|child| !child.is_hide_set() && child.get_name() != "help")
    {
        let mut path = path.clone();
        path.push(child.get_name().to_string());
        visit(child, path, tools);
    }
}

/// The global `--network` flag's clap ID; tools call it `network`.
const NETWORK_FLAG: &str = "network_flag";

/// A tool input's name: the argument's ID, except `network` for the global
/// `--network` flag.
fn property_name(argument: &clap::Arg) -> &str {
    match argument.get_id().as_str() {
        NETWORK_FLAG => "network",
        id => id,
    }
}

fn exposed(command: &Command, argument: &clap::Arg, policy: &CommandPolicy) -> bool {
    // A command that names its network positionally takes it that way.
    if argument.get_id() == NETWORK_FLAG
        && command
            .get_arguments()
            .any(|other| other.get_id() == "network")
    {
        return false;
    }
    !SKIP.contains(&argument.get_id().as_str())
        && !argument.is_hide_set()
        && argument.get_id() != "tail"
        && (argument.get_id() != "dry_run" || policy.exposes_dry_run_argument())
}

fn integer(argument: &clap::Arg) -> bool {
    let id = argument.get_value_parser().type_id();
    [
        TypeId::of::<u8>(),
        TypeId::of::<u16>(),
        TypeId::of::<u32>(),
        TypeId::of::<u64>(),
        TypeId::of::<usize>(),
        TypeId::of::<i32>(),
        TypeId::of::<i64>(),
    ]
    .into_iter()
    .any(|other| id == other)
}

fn multiple(argument: &clap::Arg) -> bool {
    matches!(argument.get_action(), ArgAction::Append)
        || argument
            .get_num_args()
            .is_some_and(|range| range.max_values() > 1)
}

fn schema(command: &Command, policy: &CommandPolicy) -> Map<String, Value> {
    let mut properties = Map::new();
    let mut required = Vec::new();
    for argument in command
        .get_arguments()
        .filter(|argument| exposed(command, argument, policy))
    {
        let name = property_name(argument);
        let mut property = if matches!(
            argument.get_action(),
            ArgAction::SetTrue | ArgAction::SetFalse
        ) {
            json!({"type":"boolean"})
        } else if integer(argument) {
            json!({"type":"integer"})
        } else {
            json!({"type":"string"})
        };
        if let Some(values) = argument.get_value_parser().possible_values() {
            property["enum"] = json!(
                values
                    .filter(|value| !value.is_hide_set())
                    .map(|value| value.get_name().to_string())
                    .collect::<Vec<_>>()
            );
        }
        if multiple(argument) {
            property = json!({"type":"array","items":property});
        }
        property["description"] = json!(
            argument
                .get_help()
                .map(ToString::to_string)
                .unwrap_or_default()
        );
        if argument.is_required_set() {
            required.push(name.to_string());
        }
        properties.insert(name.to_string(), property);
    }
    properties.insert("stdin".into(), json!({"type":"string","description":"Input for non-interactive secret/credential setters, server pairing tokens (--token-stdin), network invitations, client identities, or scripts. Never place secret values in command arguments."}));
    properties.insert("timeout_seconds".into(), json!({"type":"integer","minimum":1,"maximum":1800,"default":120,"description":"Maximum local execution time. Remote work may continue after timeout; inspect status before retrying."}));
    json!({"type":"object","properties":properties,"required":required,"additionalProperties":false}).as_object().unwrap().clone()
}

impl CommandTool {
    pub fn arguments(&self, input: &Map<String, Value>) -> Result<Vec<String>, String> {
        for name in input.keys() {
            if !self.tool.input_schema["properties"]
                .as_object()
                .unwrap()
                .contains_key(name)
            {
                return Err(format!("Unknown argument: {name}"));
            }
        }
        let mut arguments = self.path.clone();
        let mut positionals = Vec::new();
        for argument in self
            .command
            .get_arguments()
            .filter(|argument| exposed(&self.command, argument, self.policy))
        {
            let name = property_name(argument);
            let Some(value) = input.get(name) else {
                if argument.is_required_set() {
                    return Err(format!("Missing required argument: {name}"));
                }
                continue;
            };
            if matches!(
                argument.get_action(),
                ArgAction::SetTrue | ArgAction::SetFalse
            ) {
                let enabled = value
                    .as_bool()
                    .ok_or_else(|| format!("{name} must be boolean"))?;
                if enabled {
                    arguments.push(format!("--{}", argument.get_long().unwrap()));
                }
                continue;
            }
            let values: Vec<&Value> = if multiple(argument) {
                value
                    .as_array()
                    .ok_or_else(|| format!("{name} must be an array"))?
                    .iter()
                    .collect()
            } else {
                vec![value]
            };
            let mut rendered = Vec::new();
            for value in values {
                rendered.push(if integer(argument) {
                    value
                        .as_i64()
                        .map(|value| value.to_string())
                        .ok_or_else(|| format!("{name} must be an integer"))?
                } else {
                    value
                        .as_str()
                        .ok_or_else(|| format!("{name} must be a string"))?
                        .to_string()
                });
            }
            if let Some(long) = argument.get_long() {
                for value in rendered {
                    arguments.push(format!("--{long}={value}"));
                }
            } else {
                positionals.push((argument.get_index().unwrap_or(0), rendered));
            }
        }
        positionals.sort_by_key(|(index, _)| *index);
        if positionals.iter().any(|(_, values)| !values.is_empty()) {
            arguments.push("--".into());
        }
        for (_, values) in positionals {
            arguments.extend(values);
        }
        if self.path == ["dev"] {
            arguments.push("--background".into());
        }
        // Clap remains the source of truth for ranges, enums, and conflicts.
        let mut validation = vec!["tako".to_string()];
        validation.extend(arguments.clone());
        Cli::try_parse_from(validation).map_err(|error| error.to_string())?;
        Ok(arguments)
    }
}

use clap::Parser;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn database_previews_are_exposed_for_commands_that_can_write() {
        let tools = catalog();
        for name in [
            "tako_db_migration_new",
            "tako_db_migration_apply",
            "tako_db_reset",
        ] {
            let tool = &tools[name].tool;
            assert_eq!(
                tool.input_schema["properties"]["dry_run"]["type"],
                "boolean"
            );
            assert_eq!(
                tool.annotations.as_ref().unwrap().read_only_hint,
                Some(false)
            );
        }
    }

    #[test]
    fn kv_tools_distinguish_reads_from_mutations_with_previews() {
        let tools = catalog();
        for command in ["backup", "restore", "import", "export"] {
            let tool = &tools[&format!("tako_kv_{command}")].tool;
            assert_eq!(
                tool.input_schema["properties"]["dry_run"]["type"],
                "boolean"
            );
            assert_eq!(
                tool.annotations.as_ref().unwrap().read_only_hint,
                Some(false)
            );
        }
        for command in ["get", "backups"] {
            let tool = &tools[&format!("tako_kv_{command}")].tool;
            assert!(tool.input_schema["properties"].get("dry_run").is_none());
            assert_eq!(
                tool.annotations.as_ref().unwrap().read_only_hint,
                Some(true)
            );
            assert_eq!(
                tool.annotations.as_ref().unwrap().destructive_hint,
                Some(false)
            );
        }
    }
}
