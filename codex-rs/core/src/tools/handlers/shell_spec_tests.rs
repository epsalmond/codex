use super::*;
use pretty_assertions::assert_eq;
use std::collections::BTreeMap;

fn windows_shell_guidance_description() -> String {
    format!("\n\n{}", windows_shell_guidance())
}

#[test]
fn exec_command_tool_matches_expected_spec() {
    let tool = create_exec_command_tool(
        ExecCommandHandlerOptions {
            include_windows_shell_guidance: cfg!(windows),
            has_powershell: crate::shell::default_user_shell().shell_type
                == crate::shell::ShellType::PowerShell,
            ..Default::default()
        },
        ShellToolContext::Direct,
    );

    let description = if cfg!(windows) {
        format!(
            "Runs a command in a PTY, returning output or a session ID for ongoing interaction. Session IDs are local to this agent; ask the launching agent to interact with its sessions.{}",
            windows_shell_guidance_description()
        )
    } else {
        "Runs a command in a PTY, returning output or a session ID for ongoing interaction. Session IDs are local to this agent; ask the launching agent to interact with its sessions."
            .to_string()
    };
    let yield_time_ms_description = if cfg!(windows) {
        "Maximum time to wait before returning a session ID for a still-running command. Commands that finish sooner return immediately. For ordinary commands, omit this parameter to use the 10000 ms default. Effective range on Windows is 10000-30000 ms."
    } else {
        "Wait before yielding output. Defaults to 10000 ms; effective range is 250-30000 ms."
    };

    let mut properties = BTreeMap::from([
        (
            "cmd".to_string(),
            JsonSchema::string(Some("Shell command to execute.".to_string())),
        ),
        (
            "title".to_string(),
            JsonSchema::string(Some(
                "Optional short, human-readable title for this command in pending-work status views. Display-only.".to_string(),
            )),
        ),
        (
            "workdir".to_string(),
            JsonSchema::string(Some(
                    "Working directory for the command. Defaults to the turn cwd."
                        .to_string(),
                )),
        ),
        (
            "shell".to_string(),
            JsonSchema::string(Some(
                    "Shell binary to launch. Defaults to the user's default shell.".to_string(),
                )),
        ),
        (
            "tty".to_string(),
            JsonSchema::boolean(Some(
                    "True allocates a PTY for the command; false or omitted uses plain pipes."
                        .to_string(),
                )),
        ),
        (
            "work_kind".to_string(),
            JsonSchema::string_enum(
                vec![json!("task"), json!("service")],
                Some("Use `task` (the default) for finite work whose completion should wake you when automatic delivery is enabled. A `service` stays owned until session shutdown, can outlive the current assignment, and does not keep it or exec drain open; its exit may be recorded without waking you. If an event from a service should wake you, start a separate `task` that waits for the event and exits with the result (for example, run a tunnel as a `service` and the one-shot command waiting for an approval as a `task`). TTY allocation does not change the kind.".to_string()),
            ),
        ),
        (
            "yield_time_ms".to_string(),
            JsonSchema::number(Some(yield_time_ms_description.to_string())),
        ),
        (
            "max_output_tokens".to_string(),
            JsonSchema::number(Some(
                    "Output token budget. Defaults to 10000 tokens; larger requests may be capped by policy.".to_string(),
                )),
        ),
        (
            "login".to_string(),
            JsonSchema::boolean(Some(
                    if crate::shell::default_user_shell().shell_type == crate::shell::ShellType::PowerShell {
                        "Login-shell startup. In PowerShell, false skips profiles. Keep them enabled for profile-defined commands, even unattended. Omit to inherit."
                    } else {
                        "Request login-shell startup. Omit to inherit."
                    }.to_string(),
                )),
        ),
    ]);
    properties.extend(create_approval_parameters(
        /*exec_permission_approvals_enabled*/ false,
    ));

    assert_eq!(
        tool,
        ToolSpec::Function(ResponsesApiTool {
            name: "exec_command".to_string(),
            description,
            strict: false,
            defer_loading: None,
            parameters: JsonSchema::object(
                properties,
                Some(vec!["cmd".to_string()]),
                Some(false.into())
            ),
            output_schema: Some(unified_exec_output_schema().into()),
        })
    );
}

#[test]
fn login_description_follows_the_reported_shell() {
    for (has_powershell, expected) in [
        (false, "Request login-shell startup. Omit to inherit."),
        (
            true,
            "Login-shell startup. In PowerShell, false skips profiles. Keep them enabled for profile-defined commands, even unattended. Omit to inherit.",
        ),
    ] {
        let ToolSpec::Function(tool) = create_exec_command_tool(
            ExecCommandHandlerOptions {
                has_powershell,
                ..Default::default()
            },
            ShellToolContext::Direct,
        ) else {
            panic!("expected a function tool")
        };
        let schema = serde_json::to_value(tool.parameters).unwrap();
        assert_eq!(schema["properties"]["login"]["description"], expected);
    }
}

#[test]
fn exec_command_work_kind_description_explains_task_wake_and_service_lifetime() {
    let expected = "Use `task` (the default) for finite work whose completion should wake you when automatic delivery is enabled. A `service` stays owned until session shutdown, can outlive the current assignment, and does not keep it or exec drain open; its exit may be recorded without waking you. If an event from a service should wake you, start a separate `task` that waits for the event and exits with the result (for example, run a tunnel as a `service` and the one-shot command waiting for an approval as a `task`). TTY allocation does not change the kind.";
    for context in [ShellToolContext::Direct, ShellToolContext::CodeMode] {
        let ToolSpec::Function(tool) =
            create_exec_command_tool(ExecCommandHandlerOptions::default(), context)
        else {
            panic!("expected a function tool");
        };
        let schema = serde_json::to_value(tool.parameters).unwrap();
        assert_eq!(schema["properties"]["work_kind"]["description"], expected);
    }
}

#[test]
fn write_stdin_tool_matches_expected_spec() {
    let tool = create_write_stdin_tool(
        ShellToolContext::Direct,
        /*automatic_completion*/ false,
    );

    let properties = BTreeMap::from([
        (
            "session_id".to_string(),
            JsonSchema::number(Some(
                "Session ID returned by this agent's exec_command. IDs are local to each agent; use only this agent's IDs.".to_string(),
            )),
        ),
        (
            "chars".to_string(),
            JsonSchema::string(Some(
                "Bytes to write to stdin. Defaults to empty, which retrieves session output without writing input.".to_string(),
            )),
        ),
        (
            "yield_time_ms".to_string(),
            JsonSchema::number(Some(
                "Wait before yielding output. Non-empty writes default to 250 ms and cap at 30000 ms; empty-input reads wait 5000-300000 ms by default.".to_string(),
            )),
        ),
        (
            "max_output_tokens".to_string(),
            JsonSchema::number(Some(
                "Output token budget. Defaults to 10000 tokens; larger requests may be capped by policy.".to_string(),
            )),
        ),
    ]);

    assert_eq!(
        tool,
        ToolSpec::Function(ResponsesApiTool {
            name: "write_stdin".to_string(),
            description:
                "Writes characters to an existing unified exec session owned by this agent and returns recent output. Ask the launching agent to interact with its sessions."
                    .to_string(),
            strict: false,
            defer_loading: None,
            parameters: JsonSchema::object(
                properties,
                Some(vec!["session_id".to_string()]),
                Some(false.into())
            ),
            output_schema: Some(unified_exec_output_schema().into()),
        })
    );
}

#[test]
fn request_permissions_tool_includes_full_permission_schema() {
    let ToolSpec::Namespace(namespace) =
        create_request_permissions_tool(/*per_environment_context*/ true)
    else {
        panic!("expected permissions namespace");
    };

    let properties = BTreeMap::from([
        (
            "reason".to_string(),
            JsonSchema::string(Some(
                "Optional short explanation for why additional permissions are needed.".to_string(),
            )),
        ),
        (
            "environment_id".to_string(),
            JsonSchema::string(Some(
                "ID from <environment_context>. Required when more than one environment is attached.".to_string(),
            )),
        ),
        ("permissions".to_string(), permission_profile_schema()),
    ]);

    assert_eq!(
        namespace.tools,
        vec![ResponsesApiNamespaceTool::Function(ResponsesApiTool {
            name: "request_permissions".to_string(),
            description: "Request additional filesystem or network permissions from the user and wait for the client to grant a subset of the requested permission profile. `environment_id` is required when more than one environment is attached. Relative filesystem paths resolve against the selected environment cwd. Granted permissions apply automatically to later shell-like commands in the current turn, or for the rest of the session if the client approves them at session scope.".to_string(),
            strict: false,
            defer_loading: None,
            parameters: JsonSchema::object(
                properties,
                Some(vec!["permissions".to_string()]),
                Some(false.into())
            ),
            output_schema: None,
        })]
    );
}
