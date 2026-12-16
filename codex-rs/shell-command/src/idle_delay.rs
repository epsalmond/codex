//! Recognizes obvious idle shell delay commands (bare `sleep` or `sleep` chained only to trivial
//! acknowledgement commands) so wake-mode tool handlers can reject them before spawning a process.

use std::path::PathBuf;

use tree_sitter::Node;

use crate::bash::try_parse_shell;
use crate::powershell::extract_powershell_command;
use crate::powershell::parse_powershell_script_into_plain_commands;
use crate::shell_detect::ShellType;
use crate::shell_detect::detect_shell_type;

const MAX_SHELL_UNWRAP_DEPTH: usize = 4;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SimpleCommandKind {
    Sleep,
    TrivialAck,
    Other,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ShellDialect {
    Posix,
    PowerShell,
}

/// Returns `true` when `command` is an obvious idle delay (a bare `sleep` / `Start-Sleep`, or one
/// chained via `&&`, `;`, or newlines only to trivial acknowledgement commands like `echo`,
/// `printf`, `true`, `:`, or further sleeps), including simple shell wrappers (`sh -c`,
/// `bash -lc`, `pwsh -Command`, etc.).
pub fn is_idle_shell_delay(command: &[String]) -> bool {
    is_idle_shell_delay_inner(command, /*depth*/ 0)
}

fn is_idle_shell_delay_inner(command: &[String], depth: usize) -> bool {
    if command.is_empty() || depth > MAX_SHELL_UNWRAP_DEPTH {
        return false;
    }

    if let Some(script) = extract_posix_shell_script(command) {
        return is_idle_posix_shell_script(script, depth + 1);
    }

    if let Some((_, script)) = extract_powershell_command(command) {
        return is_idle_powershell_script(script, depth + 1);
    }

    matches!(
        classify_simple_command(command, ShellDialect::Posix, depth),
        SimpleCommandKind::Sleep
    )
}

fn is_idle_posix_shell_script(script: &str, depth: usize) -> bool {
    if depth > MAX_SHELL_UNWRAP_DEPTH {
        return false;
    }
    let Some(commands) = parse_sequential_posix_commands(script) else {
        return false;
    };
    is_idle_command_sequence(&commands, ShellDialect::Posix, depth)
}

fn is_idle_powershell_script(script: &str, depth: usize) -> bool {
    if depth > MAX_SHELL_UNWRAP_DEPTH {
        return false;
    }
    let Some(commands) = parse_powershell_script_into_plain_commands(script) else {
        return false;
    };
    is_idle_command_sequence(&commands, ShellDialect::PowerShell, depth)
}

fn is_idle_command_sequence(commands: &[Vec<String>], dialect: ShellDialect, depth: usize) -> bool {
    if commands.is_empty() {
        return false;
    }
    let mut saw_sleep = false;
    for cmd in commands {
        match classify_simple_command(cmd, dialect, depth) {
            SimpleCommandKind::Sleep => saw_sleep = true,
            SimpleCommandKind::TrivialAck => {}
            SimpleCommandKind::Other => return false,
        }
    }
    saw_sleep
}

fn classify_simple_command(
    words: &[String],
    dialect: ShellDialect,
    depth: usize,
) -> SimpleCommandKind {
    if words.is_empty() {
        return SimpleCommandKind::Other;
    }

    if depth < MAX_SHELL_UNWRAP_DEPTH {
        if let Some(script) = extract_posix_shell_script(words) {
            return if is_idle_posix_shell_script(script, depth + 1) {
                SimpleCommandKind::Sleep
            } else {
                SimpleCommandKind::Other
            };
        }
        if let Some((_, script)) = extract_powershell_command(words) {
            return if is_idle_powershell_script(script, depth + 1) {
                SimpleCommandKind::Sleep
            } else {
                SimpleCommandKind::Other
            };
        }
    }

    let words = strip_benign_command_prefix(words);
    let Some((first, args)) = words.split_first() else {
        return SimpleCommandKind::Other;
    };
    let name = command_basename(first);

    if is_sleep_command(name, args, dialect) {
        return SimpleCommandKind::Sleep;
    }

    if is_trivial_ack_command(name, args, dialect) {
        return SimpleCommandKind::TrivialAck;
    }

    SimpleCommandKind::Other
}

fn extract_posix_shell_script(command: &[String]) -> Option<&str> {
    let shell = command.first()?;
    if !matches!(
        detect_shell_type(PathBuf::from(shell)),
        Some(ShellType::Zsh | ShellType::Bash | ShellType::Sh)
    ) {
        return None;
    }
    match command {
        [_, flag, script] if matches!(flag.as_str(), "-c" | "-lc" | "-cl") => Some(script),
        [_, first_flag, second_flag, script]
            if (first_flag == "-l" && second_flag == "-c")
                || (first_flag == "-c" && second_flag == "-l") =>
        {
            Some(script)
        }
        _ => None,
    }
}

fn strip_benign_command_prefix(mut words: &[String]) -> &[String] {
    loop {
        match words {
            [head, rest @ ..] if (head == "command" || head == "exec") && !rest.is_empty() => {
                if rest.first().is_some_and(|arg| arg == "--") {
                    if rest.len() > 1 {
                        words = &rest[1..];
                        continue;
                    }
                    break;
                }
                if rest.first().is_some_and(|arg| arg.starts_with('-')) {
                    break;
                }
                words = rest;
            }
            _ => break,
        }
    }
    words
}

fn command_basename(word: &str) -> &str {
    word.rsplit(['/', '\\']).next().unwrap_or(word)
}

fn is_sleep_command(name: &str, args: &[String], dialect: ShellDialect) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower == "start-sleep" {
        return is_powershell_sleep_args(args);
    }
    if lower == "sleep" || lower == "sleep.exe" {
        if dialect == ShellDialect::PowerShell && is_powershell_sleep_args(args) {
            return true;
        }
        return is_posix_sleep_args(args);
    }
    false
}

fn is_posix_sleep_args(args: &[String]) -> bool {
    let args = match args.split_first() {
        Some((first, rest)) if first == "--" => rest,
        _ => args,
    };
    !args.is_empty() && args.iter().all(|arg| is_posix_sleep_duration(arg))
}

fn is_posix_sleep_duration(arg: &str) -> bool {
    if arg.is_empty() {
        return false;
    }
    if arg.eq_ignore_ascii_case("inf") || arg.eq_ignore_ascii_case("infinity") {
        return true;
    }
    let numeric = arg
        .strip_suffix(['s', 'm', 'h', 'd', 'S', 'M', 'H', 'D'])
        .unwrap_or(arg);
    is_unsigned_decimal(numeric)
}

fn is_powershell_sleep_args(args: &[String]) -> bool {
    if args.is_empty() {
        return false;
    }
    if args.len() == 1 {
        return is_unsigned_decimal(&args[0]);
    }
    let mut index = 0;
    let mut saw_duration = false;
    while index < args.len() {
        let flag = args[index].to_ascii_lowercase();
        if matches!(flag.as_str(), "-seconds" | "-s" | "-milliseconds" | "-ms") {
            let Some(value) = args.get(index + 1) else {
                return false;
            };
            if !is_unsigned_decimal(value) {
                return false;
            }
            saw_duration = true;
            index += 2;
        } else {
            return false;
        }
    }
    saw_duration
}

fn is_unsigned_decimal(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    let mut saw_digit = false;
    let mut saw_dot = false;
    for byte in text.bytes() {
        if byte.is_ascii_digit() {
            saw_digit = true;
        } else if byte == b'.' && !saw_dot {
            saw_dot = true;
        } else {
            return false;
        }
    }
    saw_digit
}

fn is_trivial_ack_command(name: &str, args: &[String], dialect: ShellDialect) -> bool {
    match name {
        "echo" | "true" | ":" => true,
        "printf" => !args.first().is_some_and(|arg| arg == "-v"),
        _ if dialect == ShellDialect::PowerShell => {
            matches!(
                name.to_ascii_lowercase().as_str(),
                "echo" | "printf" | "write-output" | "write-host"
            )
        }
        _ => false,
    }
}

/// Parses a POSIX shell script consisting solely of simple literal commands joined by `&&`, `;`,
/// or newlines (ignoring comments). Pipelines, `||`, background `&`, redirections, subshells,
/// expansions, and control flow all return `None`.
fn parse_sequential_posix_commands(script: &str) -> Option<Vec<Vec<String>>> {
    let tree = try_parse_shell(script)?;
    let root = tree.root_node();
    if root.has_error() {
        return None;
    }

    const ALLOWED_NAMED_KINDS: &[&str] = &[
        "program",
        "list",
        "command",
        "command_name",
        "word",
        "string",
        "string_content",
        "raw_string",
        "ansi_c_string",
        "number",
        "concatenation",
        "comment",
    ];
    const ALLOWED_PUNCT_TOKENS: &[&str] = &["&&", ";", "\"", "'"];

    let mut cursor = root.walk();
    let mut stack = vec![root];
    let mut command_nodes = Vec::new();
    while let Some(node) = stack.pop() {
        let kind = node.kind();
        if node.is_named() {
            if !ALLOWED_NAMED_KINDS.contains(&kind) {
                return None;
            }
            if kind == "comment" {
                continue;
            }
            if matches!(kind, "word" | "number") && !is_literal_word_or_number(node, script) {
                return None;
            }
            if kind == "command" {
                command_nodes.push(node);
            }
        } else if !(ALLOWED_PUNCT_TOKENS.contains(&kind) || kind.trim().is_empty()) {
            return None;
        }
        for child in node.children(&mut cursor) {
            stack.push(child);
        }
    }

    command_nodes.sort_by_key(Node::start_byte);

    let mut commands = Vec::with_capacity(command_nodes.len());
    for node in command_nodes {
        commands.push(parse_plain_command(node, script)?);
    }
    Some(commands)
}

fn parse_plain_command(cmd: Node<'_>, src: &str) -> Option<Vec<String>> {
    if cmd.kind() != "command" {
        return None;
    }
    let mut words = Vec::new();
    let mut cursor = cmd.walk();
    for child in cmd.named_children(&mut cursor) {
        match child.kind() {
            "command_name" => {
                let word_node = child.named_child(0)?;
                words.push(parse_literal_word(word_node, src)?);
            }
            _ => words.push(parse_literal_word(child, src)?),
        }
    }
    Some(words)
}

fn parse_literal_word(node: Node<'_>, src: &str) -> Option<String> {
    match node.kind() {
        "word" | "number" if is_literal_word_or_number(node, src) => {
            Some(node.utf8_text(src.as_bytes()).ok()?.to_owned())
        }
        "string" => parse_double_quoted_literal(node, src),
        "raw_string" => node
            .utf8_text(src.as_bytes())
            .ok()?
            .strip_prefix('\'')
            .and_then(|s| s.strip_suffix('\''))
            .map(str::to_owned),
        "ansi_c_string" => node
            .utf8_text(src.as_bytes())
            .ok()?
            .strip_prefix("$'")
            .and_then(|s| s.strip_suffix('\''))
            .map(str::to_owned),
        "concatenation" => {
            let mut concatenated = String::new();
            let mut cursor = node.walk();
            for part in node.named_children(&mut cursor) {
                concatenated.push_str(&parse_literal_word(part, src)?);
            }
            (!concatenated.is_empty()).then_some(concatenated)
        }
        _ => None,
    }
}

fn parse_double_quoted_literal(node: Node<'_>, src: &str) -> Option<String> {
    if node.kind() != "string" {
        return None;
    }
    let mut cursor = node.walk();
    for part in node.named_children(&mut cursor) {
        if part.kind() != "string_content" {
            return None;
        }
    }
    let raw = node.utf8_text(src.as_bytes()).ok()?;
    let stripped = raw.strip_prefix('"')?.strip_suffix('"')?;
    let mut out = String::with_capacity(stripped.len());
    let mut chars = stripped.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some(next @ ('"' | '\\' | '$' | '`')) => out.push(next),
                Some('\n') => {}
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => return None,
            }
        } else {
            out.push(ch);
        }
    }
    Some(out)
}

fn is_literal_word_or_number(node: Node<'_>, src: &str) -> bool {
    if !matches!(node.kind(), "word" | "number") {
        return false;
    }
    let mut cursor = node.walk();
    node.named_children(&mut cursor).next().is_none()
        && node.utf8_text(src.as_bytes()).is_ok_and(|word| {
            !word.starts_with('=')
                && !word.contains(['{', '}', '*', '?', '[', ']', '\\', '~', '^', '#', '$', '`'])
        })
}

#[cfg(test)]
#[path = "idle_delay_tests.rs"]
mod tests;
