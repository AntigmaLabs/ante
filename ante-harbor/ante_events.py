from __future__ import annotations

import base64
import binascii
import hashlib
import json
import re
from collections.abc import Iterable, Iterator
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from harbor.models.trajectories import (
    Agent,
    FinalMetrics,
    Metrics,
    Observation,
    ObservationResult,
    Step,
    ToolCall,
    Trajectory,
)


USAGE_FIELDS = (
    ("input_tokens", "n_input_tokens"),
    ("output_tokens", "n_output_tokens"),
    ("cache_read_tokens", "n_cache_tokens"),
    ("cache_write_tokens", "n_cache_creation_tokens"),
)

EFFORT_METADATA_KEY = "effort"
CACHE_CREATION_METADATA_KEY = "n_cache_creation_tokens"
FAILURE_CLASS_METADATA_KEY = "failure_class"
STEPS_METADATA_KEY = "steps"

MALFORMED_TOOL_ERROR_CODES = {
    "invalid_tool_arguments",
    "missing_function_name",
}

DIAGNOSTIC_FAILURE_CLASS_PRIORITY = (
    "invalid_multimodal_payload",
    "vision_unsupported",
    "provider_endpoint_unavailable",
    "rate_limited",
    "timeout",
    "model_error",
)


@dataclass(frozen=True)
class FinalTurnFailure:
    kind: str | None
    failure_class: str | None
    detail_text: str


def is_number(value: Any) -> bool:
    return isinstance(value, (int, float)) and not isinstance(value, bool)


def _usage_token_count(usage: dict[str, Any], field: str) -> Any:
    # Older Ante event logs used cache_creation_tokens for cache writes.
    if field == "cache_write_tokens" and field not in usage:
        field = "cache_creation_tokens"
    return usage.get(field)


def usage_from_event(event_msg: dict[str, Any]) -> dict[str, Any] | None:
    """Return a UsageUpdate payload from one Ante EventMsg object."""
    event = event_msg.get("event")
    update = event.get("UsageUpdate") if isinstance(event, dict) else None
    usage = update.get("usage") if isinstance(update, dict) else None
    return usage if isinstance(usage, dict) else None


def _turn_steps(data: Any) -> int | None:
    value = data.get("steps") if isinstance(data, dict) else None
    return value if type(value) is int and value >= 0 else None


def total_steps_from_events(events: Iterable[dict[str, Any]]) -> int | None:
    """Sum exact root turn counts, leaving legacy totals unknown."""
    counts = [
        count
        for name, data in map(_event_name_data, events)
        if name == "TurnEnd" and (count := _turn_steps(data)) is not None
    ]
    return sum(counts) if counts else None


def _parent_step_events(
    events: Iterable[dict[str, Any]],
) -> Iterator[tuple[str | None, Any, dict[str, Any]]]:
    """Exclude auxiliary usage from parent steps. Accounting uses the original stream."""
    active_agents: set[str] = set()
    after_compaction = False
    for event in events:
        name, data = _event_name_data(event)
        if name in ("TurnStart", "TurnEnd"):
            active_agents.clear()
        elif name == "ToolStart" and isinstance(data, dict) and data.get("name") == "Agent":
            if call_id := _id_text(data.get("id")):
                active_agents.add(call_id)
        elif name == "ToolEnd" and isinstance(data, dict):
            if call_id := _id_text(data.get("tool_use_id")):
                active_agents.discard(call_id)

        # Agent relays omit context, but so can root calls with an unknown window.
        if name == "UsageUpdate" and isinstance(data, dict) and (
            after_compaction or (active_agents and data.get("context") is None)
        ):
            after_compaction = False
            continue
        # Only a successful fold emits its own usage immediately after CompactEnd.
        after_compaction = (
            name == "CompactEnd" and isinstance(data, dict) and data.get("summary") is not None
        )
        yield name, data, event


def incomplete_steps_lower_bound_from_events(events: Iterable[dict[str, Any]]) -> int | None:
    """Count observed parent responses. Their tools run within the same step."""
    total = 0
    pending = None
    incomplete = False
    for name, data, _ in _parent_step_events(events):
        if name == "TurnStart":
            if pending is not None:
                total += pending
                incomplete = True
            pending = 0
        elif name == "TurnEnd":
            count = _turn_steps(data)
            total += (pending or 0) if count is None else count
            pending = None
        elif pending is not None and name == "UsageUpdate":
            pending += 1
    if pending is not None:
        return total + pending
    return total if incomplete else None


def event_from_line(line: str) -> dict[str, Any] | None:
    """Return one Ante EventMsg JSONL object, if present."""
    line = line.strip()
    if not line.startswith("{"):
        return None
    try:
        event_msg = json.loads(line)
    except json.JSONDecodeError:
        return None
    return event_msg if isinstance(event_msg, dict) else None


def events_from_text(output: str) -> list[dict[str, Any]]:
    """Parse Ante's mixed stdout/log stream into EventMsg objects once."""
    # JSONL records end at physical LF bytes. Unicode line separators are valid
    # inside JSON strings and must not split an event (as str.splitlines does).
    return [event for line in output.split("\n") if (event := event_from_line(line))]


def tool_call_stats_from_events(events: Iterable[dict[str, Any]]) -> dict[str, Any]:
    """Count tool calls, error results, and malformed model calls."""
    calls = set()
    errors = set()
    malformed = set()

    for event_msg in events:
        name, data = _event_name_data(event_msg)
        if name == "ToolStart" and isinstance(data, dict):
            call_id = _id_text(data.get("id"))
            if call_id is None:
                continue
            calls.add(call_id)
            if (
                isinstance(data.get("malformed_args"), dict)
                or data.get("name") == "missing_function_name"
            ):
                malformed.add(call_id)
        elif name == "ToolEnd" and isinstance(data, dict):
            call_id = _id_text(data.get("tool_use_id"))
            if call_id is None:
                continue
            calls.add(call_id)
            if data.get("status") != "Completed":
                errors.add(call_id)
            result = data.get("result_json")
            if isinstance(result, dict) and result.get("error") in MALFORMED_TOOL_ERROR_CODES:
                malformed.add(call_id)

    return {
        "total": len(calls),
        "errors": len(errors),
        "malformed": len(malformed),
    }


def classify_diagnostic_text(text: str) -> str | None:
    """Classify model diagnostics without matching words in unrelated task logs."""
    text = text.lower()
    if "multimodal" in text and any(
        token in text
        for token in (
            "data is corrupted or cannot be processed",
            "invalid request",
            "http 400",
            "400 bad request",
        )
    ):
        return "invalid_multimodal_payload"
    unsupported = re.search(
        r"(?:image inputs?|vision) (?:(?:is|are) not |isn't |not )supported"
        r"|(?:does not|doesn't|do not) support (?:image|vision)|text[- ]only model",
        text,
    )
    if "no endpoints available" in text or "no endpoints found" in text:
        if unsupported or "image input" in text or "vision" in text:
            return "vision_unsupported"
        return "provider_endpoint_unavailable"
    if unsupported:
        return "vision_unsupported"
    if any(token in text for token in ("rate limit", "ratelimit", "too many requests", "429")):
        return "rate_limited"
    return "timeout" if "timeout" in text else None


def final_turn_failure(events: list[dict[str, Any]]) -> FinalTurnFailure | None:
    """Only the last root turn has a verdict. A later check can recover."""
    for event in reversed(events):
        name, data = _event_name_data(event)
        if name != "TurnEnd":
            continue
        status = data.get("status") if isinstance(data, dict) else None
        error = status.get("Error") if isinstance(status, dict) else None
        if not isinstance(error, dict):
            return None
        kind = error.get("kind") if isinstance(error.get("kind"), str) else None
        details = [
            f"kind: {kind}" if kind else "",
            error.get("headline"),
            *(error.get("details") or []),
        ]
        text = "\n".join(str(item) for item in details if item)
        fallback = "model_error" if kind else None
        if kind in ("rate_limited", "timeout"):
            fallback = kind
        return FinalTurnFailure(kind, classify_diagnostic_text(text) or fallback, text)
    return None


def merge_diagnostic_failure_classes(values: Iterable[Any]) -> str | None:
    """Resolve several step-level diagnostic classes with stable precedence."""
    classes = {
        value
        for value in values
        if isinstance(value, str) and value in DIAGNOSTIC_FAILURE_CLASS_PRIORITY
    }
    return next(
        (value for value in DIAGNOSTIC_FAILURE_CLASS_PRIORITY if value in classes),
        None,
    )


def fallback_failure_class(
    error_type: str,
    error_message: str,
    reward: Any,
    phase: str | None = None,
) -> str | None:
    """Classify Harbor data only when the adapter recorded no final failure."""
    if phase in {"environment_setup", "agent_setup"}:
        return "setup_error"
    if error_type:
        if "NonZeroAgentExitCodeError" in error_type:
            return "agent_exit"
        if "TimeoutError" in error_type:
            return "timeout"
        is_model_error = error_type.startswith("Api") or error_type in {
            "AgentAuthenticationError",
            "AgentSafetyRefusalError",
            "ContextWindowExceededError",
            "NetworkConnectionError",
            "NoEndpointsError",
            "UnknownApiError",
        }
        if is_model_error:
            if diagnostic_class := classify_diagnostic_text(f"{error_type}\n{error_message}"):
                return diagnostic_class
            return "model_error"
        if "Agent" in error_type:
            return "agent_error"
        return "harness_error"
    return "verifier_fail" if not (is_number(reward) and reward > 0) else None


def accumulate_usage_from_events(events: Iterable[dict[str, Any]]) -> dict[str, int | None] | None:
    """Unreported cache writes must stay distinct from an explicit zero."""
    totals = {}
    for event in events:
        usage = usage_from_event(event)
        if usage is None:
            continue
        for source, target in USAGE_FIELDS:
            value = _usage_token_count(usage, source)
            if type(value) is int:
                totals[target] = totals.get(target, 0) + value
    if not totals:
        return None
    return {
        key: totals.get(key, None if key == CACHE_CREATION_METADATA_KEY else 0)
        for _, key in USAGE_FIELDS
    }


def prompt_tiers(price: dict[str, Any]) -> list[dict[str, Any]]:
    """A price row's prompt-length overrides, ascending by threshold.

    Only overrides conditioned solely on ``min_prompt_tokens`` qualify; time-of-day
    overrides stay informational because they depend on the provider's clock.
    """
    tiers = [
        tier
        for tier in price.get("pricing_overrides") or ()
        if isinstance(tier, dict)
        and is_number(tier.get("min_prompt_tokens"))
        and not {"utc_days", "utc_start", "utc_end"} & tier.keys()
    ]
    return sorted(tiers, key=lambda tier: tier["min_prompt_tokens"])


def rates_for_prompt(price: dict[str, Any], prompt_tokens: Any) -> dict[str, Any]:
    """Rate row for one request: the highest prompt tier its prompt exceeds."""
    rates = price
    for tier in prompt_tiers(price):
        if is_number(prompt_tokens) and prompt_tokens > tier["min_prompt_tokens"]:
            rates = {**price, **tier}
    return rates


def token_cost_usd(
    rates: dict[str, Any], inp: Any, out: Any, cache_read: Any, cache_creation: Any
) -> float:
    """USD for cache-inclusive token counts at per-1M-token ``rates``.

    Cache reads and writes are peeled off the input count before the fresh-input
    rate applies; absent cache rates fall back to the input rate.
    """
    inp = inp if is_number(inp) else 0
    out = out if is_number(out) else 0
    cache_read = cache_read if is_number(cache_read) else 0
    cache_creation = cache_creation if is_number(cache_creation) else 0
    fresh = max(inp - cache_read - cache_creation, 0)
    p_in = rates.get("input", 0.0)
    return (
        fresh * p_in
        + cache_read * rates.get("cache_read", p_in)
        + cache_creation * rates.get("cache_write", p_in)
        + out * rates.get("output", 0.0)
    ) / 1_000_000


def request_cost_usd(price: dict[str, Any], usage: dict[str, Any]) -> float:
    """USD for one ``UsageUpdate`` payload, at the tier its prompt reaches."""
    return token_cost_usd(
        rates_for_prompt(price, usage.get("input_tokens")),
        usage.get("input_tokens"),
        usage.get("output_tokens"),
        usage.get("cache_read_tokens"),
        _usage_token_count(usage, "cache_write_tokens"),
    )


def cost_usd_from_events(events: Iterable[dict[str, Any]], price: dict[str, Any]) -> float | None:
    """Price every Ante request in an event stream; None without usage events."""
    calls = [usage for event in events if (usage := usage_from_event(event))]
    if not calls:
        return None
    return sum(request_cost_usd(price, usage) for usage in calls)


def _event_name_data(event_msg: dict[str, Any]) -> tuple[str | None, Any]:
    event = event_msg.get("event") if isinstance(event_msg, dict) else None
    if not isinstance(event, dict) or not event:
        return None, None
    name = next(iter(event))
    return name, event.get(name)


def resolved_model_effort_from_events(
    events: Iterable[dict[str, Any]],
) -> str | None:
    """Return the latest effective model effort reported by Ante.

    Session events carry the fully resolved ModelSpec, so this captures catalog
    defaults as well as explicit ``--effort`` overrides. Older Ante versions
    predate the effort field and return ``None``.
    """
    effort: str | None = None
    for event_msg in events:
        name, data = _event_name_data(event_msg)
        if name not in {"SessionStart", "SessionUpdated"} or not isinstance(data, dict):
            continue
        model = data.get("model")
        value = model.get("effort") if isinstance(model, dict) else None
        if isinstance(value, str) and value:
            effort = value.lower()
    return effort


def _stringify(value: Any) -> str:
    if value is None:
        return ""
    return value if isinstance(value, str) else json.dumps(value, ensure_ascii=False)


_BINARY_MIME_FIELDS = ("mime_type", "media_type", "mimeType")


def redact_binary_payloads(value: Any) -> int:
    """Replace typed base64 blobs in a JSON value with forensic metadata.

    The operation is deliberately shape-gated: only ``base64_data`` or ``data``
    fields with a sibling MIME type are candidates, and malformed base64 is left
    untouched. Returns the number of payloads replaced in place.
    """
    if isinstance(value, list):
        return sum(redact_binary_payloads(item) for item in value)
    if not isinstance(value, dict):
        return 0

    redacted = sum(redact_binary_payloads(item) for item in value.values())
    mime_type = next(
        (
            value.get(field)
            for field in _BINARY_MIME_FIELDS
            if isinstance(value.get(field), str) and value.get(field)
        ),
        None,
    )
    if mime_type is None:
        return redacted

    for field in ("base64_data", "data"):
        payload = value.get(field)
        if not isinstance(payload, str) or not payload:
            continue
        try:
            decoded = base64.b64decode(payload, validate=True)
        except (binascii.Error, ValueError):
            continue
        value[field] = {
            "redacted": True,
            "mime_type": mime_type,
            "decoded_bytes": len(decoded),
            "sha256": hashlib.sha256(decoded).hexdigest(),
        }
        redacted += 1

    return redacted


def redact_event_log_text(output: str) -> tuple[str, int]:
    """Redact typed binary payloads from copied Ante JSONL event logs."""
    lines = []
    redacted = 0
    for line in output.split("\n"):
        body = line.removesuffix("\r")
        ending = line[len(body) :]
        event_msg = event_from_line(body)
        if (
            event_msg is None
            and body.lstrip().startswith("{")
            and any(f'"{field}"' in body for field in ("base64_data", "data"))
            and any(f'"{field}"' in body for field in _BINARY_MIME_FIELDS)
        ):
            raise ValueError("Could not safely redact a binary event-log line")
        count = redact_binary_payloads(event_msg) if event_msg is not None else 0
        if count:
            line = json.dumps(event_msg, ensure_ascii=False, separators=(",", ":")) + ending
            redacted += count
        lines.append(line)
    return "\n".join(lines), redacted


def redact_trajectory_payloads(trajectory: Any) -> int:
    """Redact binary blobs, including JSON-string observations, from ATIF."""
    redacted = redact_binary_payloads(trajectory)
    if not isinstance(trajectory, dict):
        return redacted

    for step in trajectory.get("steps") or []:
        if not isinstance(step, dict):
            continue
        observation = step.get("observation")
        if not isinstance(observation, dict):
            continue
        for result in observation.get("results") or []:
            if not isinstance(result, dict) or not isinstance(result.get("content"), str):
                continue
            try:
                content = json.loads(result["content"])
            except json.JSONDecodeError:
                continue
            count = redact_binary_payloads(content)
            if count:
                result["content"] = _stringify(content)
                redacted += count
    return redacted


def _spec_label(value: Any) -> str | None:
    if isinstance(value, dict):
        return value.get("id") or value.get("name") or value.get("display_name")
    return value if isinstance(value, str) else None


def _id_text(value: Any) -> str | None:
    return str(value) if value is not None and value != "" else None


def _metrics_from_usage(usage: dict[str, Any] | None) -> Metrics | None:
    if not usage:
        return None
    metrics = {
        dest: usage[key]
        for key, dest in (
            ("input_tokens", "prompt_tokens"),
            ("output_tokens", "completion_tokens"),
            ("cache_read_tokens", "cached_tokens"),
        )
        if type(usage.get(key)) is int
    }
    writes = _usage_token_count(usage, "cache_write_tokens")
    if type(writes) is int:
        metrics["extra"] = {"cache_creation_tokens": writes}
    return Metrics(**metrics) if metrics else None


def trajectory_from_events(
    events: Iterable[dict[str, Any]],
    *,
    totals: dict[str, int | None],
    agent_name: str,
    agent_version: str,
    model_name: str | None,
) -> Trajectory | None:
    """One agent step per response; tools may arrive after the usage event."""
    steps: list[Step] = []
    current = previous = None
    session_id = None
    extra = {
        "display_name": "Ante",
        "developer": "Antigma Labs",
        "homepage": "https://ante.run",
        "repository": "https://github.com/AntigmaLabs/ante",
        "documentation": "https://docs.antigma.ai/llms.txt",
    }
    owner: dict[str, int] = {}
    updates = {}
    results = {}
    task_ids: dict[tuple[int, str], str] = {}
    task_statuses: dict[str, str | None] = {}

    def add_step(source, message, **fields) -> Step:
        step = Step(
            step_id=len(steps) + 1, timestamp=timestamp, source=source, message=message, **fields
        )
        steps.append(step)
        return step

    for name, data, event in _parent_step_events(events):
        timestamp = event.get("timestamp")
        if name in ("SessionStart", "SessionUpdated") and isinstance(data, dict):
            model_name = _spec_label(data.get("model")) or model_name
            if name == "SessionStart":
                session_id = _id_text(data.get("session_id")) or session_id
                if provider := _spec_label(data.get("provider")):
                    extra["provider_name"] = provider
                for key in ("cwd", "permission_mode"):
                    if data.get(key):
                        extra[key] = data[key]
        elif name in ("UserInput", "Info", "Error") and isinstance(data, str) and data.strip():
            if name == "UserInput":
                add_step("user", data)
            else:
                add_step("system", data, extra={"ante_event": name})
        elif name == "ShellOutput" and isinstance(data, dict):
            command = data.get("command")
            message = f"ShellOutput: {command}" if command else "ShellOutput"
            add_step("system", message, extra={"ante_event": name, **data})
        elif name in ("Thinking", "AgentMessage") and isinstance(data, str) and data.strip():
            current = current or add_step("agent", "", model_name=model_name)
            field = "reasoning_content" if name == "Thinking" else "message"
            existing = getattr(current, field)
            setattr(current, field, f"{existing}\n\n{data}" if existing else data)
        elif name == "UsageUpdate":
            previous = current or add_step("agent", "", model_name=model_name)
            previous.metrics = _metrics_from_usage(usage_from_event(event))
            previous.llm_call_count = 1
            current = None
        elif name == "TaskStart" and isinstance(data, dict):
            call_id = _id_text(data.get("tool_use_id"))
            task_id = _id_text(data.get("id"))
            if call_id not in owner or not task_id or task_id in task_statuses:
                continue
            # Capture the open call now. Later steps can reuse its ID.
            launch = (owner[call_id], call_id)
            if launch not in results and launch not in task_ids:
                task_ids[launch] = task_id
                task_statuses[task_id] = None
        elif name == "TaskEnd" and isinstance(data, dict):
            task_id = _id_text(data.get("id"))
            status = data.get("status")
            if task_id in task_statuses and task_statuses[task_id] is None:
                if isinstance(status, str) and status:
                    task_statuses[task_id] = status
        elif name == "ToolUpdate" and isinstance(data, dict):
            call_id = _id_text(data.get("tool_use_id"))
            updates.setdefault(call_id, []).append(
                {
                    "seq": data.get("seq"),
                    "message": data.get("message"),
                    "timestamp": timestamp,
                }
            )
        elif name in ("ToolStart", "ToolEnd") and isinstance(data, dict):
            key = "id" if name == "ToolStart" else "tool_use_id"
            call_id = _id_text(data.get(key)) or f"tool-{len(owner) + 1}"
            # A truncated log may lack the original ToolStart or the whole response.
            if name == "ToolStart" or call_id not in owner:
                step = current or previous or add_step("agent", "", model_name=model_name)
                args = data.get("args", {})
                call = ToolCall(
                    tool_call_id=call_id,
                    function_name=data.get("name") or "unknown",
                    arguments=args if isinstance(args, dict) else {"value": args},
                    extra={"signature": data["signature"]}
                    if data.get("signature") is not None
                    else None,
                )
                if step.tool_calls is None:
                    step.tool_calls = []
                step.tool_calls.append(call)
                owner[call_id] = step.step_id
            if name == "ToolEnd":
                details = {}
                if data.get("status") is not None:
                    details["status"] = data["status"]
                if call_id in updates:
                    details["updates"] = updates.pop(call_id)
                results[owner[call_id], call_id] = ObservationResult(
                    source_call_id=call_id,
                    content=_stringify(data.get("result_json")),
                    extra=details or None,
                )

    if not steps:
        return None

    # TaskEnd can precede or follow ToolEnd. Keep the launch status separate.
    for launch, task_id in task_ids.items():
        if (result := results.get(launch)) is not None:
            result.extra = {**(result.extra or {}), "task_id": task_id}
            if status := task_statuses[task_id]:
                result.extra["task_status"] = status

    # Assemble once in invocation order, regardless of parallel completion order.
    for step in steps:
        ordered = [
            result
            for call in step.tool_calls or []
            if (result := results.get((step.step_id, call.tool_call_id)))
        ]
        if ordered:
            step.observation = Observation(results=ordered)

    metrics = None
    if totals:
        writes = totals[CACHE_CREATION_METADATA_KEY]
        metrics = FinalMetrics(
            total_steps=len(steps),
            total_prompt_tokens=totals["n_input_tokens"],
            total_completion_tokens=totals["n_output_tokens"],
            total_cached_tokens=totals["n_cache_tokens"],
            extra={"total_cache_creation_tokens": writes} if writes is not None else None,
        )
    return Trajectory(
        session_id=session_id,
        agent=Agent(
            name=agent_name, version=agent_version, model_name=model_name, extra=extra
        ),
        steps=steps,
        final_metrics=metrics,
    )


def read_event_log_text(logs_dir: Path) -> str | None:
    """Read Harbor's downloaded Ante log without parsing it."""
    log_path = logs_dir / "ante.txt"
    try:
        return log_path.read_text(encoding="utf-8", errors="replace")
    except OSError:
        return None
