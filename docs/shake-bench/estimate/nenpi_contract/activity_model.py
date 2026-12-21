"""Literal Code Mode projection adapted from Nenpi at 0d9b97d4.

Copied the tokenizer and literal object reader from tool_activity, and adapted
activity_model.exec_operations to use the pure tool-step contract.
"""

import ast
from dataclasses import dataclass
import json
import re

from .command_classification import Step, WRITE_TOOLS, tool_leaf, tool_step


_JS_TOKEN = re.compile(
    r"(?P<comment>//[^\n]*|/\*[\s\S]*?\*/)"
    r"|(?P<string>\"(?:\\[\s\S]|[^\"\\])*\"|'(?:\\[\s\S]|[^'\\])*'|`(?:\\[\s\S]|[^`\\])*`)"
    r"|(?P<regex>/(?:\\[^\n]|[^/\\\n])+/[a-z]*)"
    r"|(?P<word>[A-Za-z_$][\w$]*)|(?P<number>[0-9]+)|(?P<other>[^\s])"
)


def _literal(token):
    if not token or token[0] not in "\"'`":
        return None
    if token[0] == "`":
        # A template with substitutions is not a literal command.
        return token[1:-1] if "${" not in token else None
    try:
        value = json.loads(token) if token[0] == '"' else ast.literal_eval(token)
        return value if isinstance(value, str) else None
    except (ValueError, SyntaxError):
        return None


def _object_properties(tokens, opening, *, numbers=False):
    """Read simple properties from a literal JS object without evaluating it."""
    fields = {}
    field_names = set()
    uncertain = False
    if opening >= len(tokens) or tokens[opening] != "{":
        return fields, field_names, uncertain

    def consume(start, end):
        nonlocal uncertain
        prop = tokens[start:end]
        if not prop:
            return
        if prop[:3] == [".", ".", "."]:
            # A spread can override any property, including a literal cmd.
            uncertain = True
            return
        if prop[0] == "[":
            # A computed top-level key can override any literal property.
            uncertain = True
            return
        if len(prop) == 1 and prop[0] == "chars":
            field_names.add("chars")
            return

        # Property values may contain arrays, member access, calls, or nested
        # objects. Only a colon immediately after a simple key is structural.
        if len(prop) < 2 or prop[1] != ":":
            return
        raw_key = prop[0]
        key = _literal(raw_key) if raw_key[:1] in ('"', "'") else raw_key
        if not isinstance(key, str):
            return
        field_names.add(key)
        fields.pop(key, None)
        if numbers and len(prop) > 3 and prop[2] == "[":
            try:
                value = ast.literal_eval("".join(prop[2:]))
            except (SyntaxError, ValueError):
                value = None
            if isinstance(value, list) and all(
                isinstance(v, (str, int)) for v in value
            ):
                fields[key] = value
        if len(prop) == 3:
            value = _literal(prop[2])
            if value is None and numbers and re.fullmatch(r"[0-9]+", prop[2]):
                value = int(prop[2])
            if value is not None:
                fields[key] = value

    start = opening + 1
    depth = 1
    stack = ["}"]
    pairs = {"{": "}", "[": "]", "(": ")"}
    for i in range(opening + 1, len(tokens)):
        token = tokens[i]
        if token in pairs:
            stack.append(pairs[token])
            depth += 1
        elif token in ("}", "]", ")"):
            if depth == 1 and token == "}":
                consume(start, i)
                return fields, field_names, uncertain
            if stack and token == stack[-1]:
                stack.pop()
                depth -= 1
        elif depth == 1 and token == ",":
            consume(start, i)
            start = i + 1
    return fields, field_names, True


@dataclass(frozen=True)
class ProjectedOperation:
    step: Step


def unknown_tool_step(name):
    return Step(write=tool_leaf(name) in WRITE_TOOLS)


def exec_operations(code):
    if not isinstance(code, str):
        return [ProjectedOperation(Step())]
    tokens = [m.group() for m in _JS_TOKEN.finditer(code) if m.lastgroup != "comment"]
    found = []
    for i in range(len(tokens) - 3):
        if tokens[i : i + 2] != ["tools", "."] or tokens[i + 3] != "(":
            continue
        name = tokens[i + 2]
        opening = i + 4
        if opening >= len(tokens) or tokens[opening] != "{":
            found.append(ProjectedOperation(unknown_tool_step(name)))
            continue
        args, names, uncertain = _object_properties(tokens, opening, numbers=True)
        if uncertain or any(key not in args for key in names):
            found.append(ProjectedOperation(unknown_tool_step(name)))
        else:
            found.append(ProjectedOperation(tool_step(name, args)))
    return found or [ProjectedOperation(Step())]
