from __future__ import annotations

import asyncio
import json
import os
import re
import shlex
import tempfile
import uuid
from collections.abc import Sequence
from pathlib import Path
from typing import Annotated, Any

from pydantic import Field, ValidationInfo, field_validator

from ante_events import (
    CACHE_CREATION_METADATA_KEY,
    EFFORT_METADATA_KEY,
    FAILURE_CLASS_METADATA_KEY,
    STEPS_METADATA_KEY,
    accumulate_usage_from_events,
    cost_usd_from_events,
    events_from_text,
    final_turn_failure,
    read_event_log_text,
    resolved_model_effort_from_events,
    total_steps_from_events,
    trajectory_from_events,
)

from harbor.agents.capabilities import AgentCapabilities
from harbor.agents.installed.base import (
    AgentAuthenticationError,
    AgentSafetyRefusalError,
    ApiConnectionClosedError,
    ApiInternalServerError,
    ApiOverloadedError,
    ApiRateLimitError,
    ApiUsageLimitError,
    BaseInstalledAgent,
    ContextWindowExceededError,
    NetworkConnectionError,
    NonZeroAgentExitCodeError,
    UnknownApiError,
    with_prompt_template,
)
from harbor.agents.options import Cli, Env, InstalledAgentOptions
from harbor.environments.base import BaseEnvironment
from harbor.models.agent.context import AgentContext
from harbor.models.task.config import MCPServerConfig
from harbor.models.trial.result import AgentInfo, ModelInfo
from harbor.utils.trajectory_utils import format_trajectory_json


_AGENT_LOG = Path("/logs/agent/ante.txt")
_SETUP_LOG = _AGENT_LOG.parent / "setup" / "stdout.txt"
_INSTRUCTION_PATH = Path("/tmp/instruction.md")
_INSTALLER_URL = "https://download.ante.run/install.sh"
_INSTALLER_MAX_BYTES = 1024 * 1024
_PROCESS_SUPERVISOR = Path(__file__).with_name("ante_process.py")
_CLEANUP_TIMEOUT_SEC = 15

ENABLE_ATIF_ENV = "ANTE_ENABLE_ATIF"
DEFAULT_ENABLE_ATIF = True

# Extra Ante behavior flags used when the caller passes none. Model/provider are
# structured inputs owned by the adapter, never part of this string. run.py
# imports this so the orchestrator and adapter defaults cannot drift.
DEFAULT_ANTE_ARGS = "--yolo --output-format json --no-session-save --no-skills"

# Skills that ship inside the Ante binary. Evals measure the model plus Ante's
# base harness, so these stay hidden even when a task supplies its own skills.
# This list is a floor: the adapter also reads the bundled skill names from the
# installed binary, so a skill added by a newer Ante is hidden as well.
BUNDLED_ANTE_SKILLS = (
    "add-provider",
    "ante-guide",
    "resume-claude",
    "resume-codex",
    "skill-creator",
    "tmux",
)
# Bundled skills are embedded in the binary under ``skills/<name>/SKILL.md``.
_BUNDLED_SKILL_PATTERN = r"skills/[a-z0-9][a-z0-9-]*/SKILL\.md"

# Task-supplied skills are copied into Ante's user-level skill directory, which
# Ante discovers regardless of the session's working directory.
_ANTE_USER_SKILLS_DIR = "$HOME/.ante/skills"
_ANTE_USER_SETTINGS = "$HOME/.ante/settings.json"
_ANTE_USER_CATALOG = "$HOME/.ante/catalog.json"

# Stdlib helper that merges an uploaded JSON payload into an Ante config file
# inside the sandbox, uploaded next to Harbor's installed-agent files.
_MERGE_JSON_SOURCE = Path(__file__).with_name("ante_merge_json.py")
_MERGE_JSON_PATH = "/installed-agent/ante_merge_json.py"
_MCP_SETTINGS_PAYLOAD_PATH = "/installed-agent/ante-mcp-settings.json"
_CATALOG_PAYLOAD_PATH = "/installed-agent/ante-catalog.json"

# Ante reaches remote MCP servers natively over Streamable HTTP and does not
# implement the older HTTP+SSE transport. A task that declares a server as
# ``sse`` is reconfigured to Streamable HTTP only when its URL is listed here,
# exactly: each entry names an endpoint verified to serve both transports.
VERIFIED_STREAMABLE_HTTP_ENDPOINTS = {
    # medical-claims-processing: @playwright/mcp@0.0.64
    # routes /sse to legacy SSE and /mcp to Streamable HTTP on the same port.
    "http://playwright-mcp:3080/sse": "http://playwright-mcp:3080/mcp",
}

_HARBOR_ERRORS = {
    "rate_limited": ApiRateLimitError,
    "overloaded": ApiOverloadedError,
    "server_error": ApiInternalServerError,
    "unexpected_eof": ApiConnectionClosedError,
    "transport": NetworkConnectionError,
    "quota": ApiUsageLimitError,
    "auth": AgentAuthenticationError,
    "oauth": AgentAuthenticationError,
    "context_overflow": ContextWindowExceededError,
    "content_policy": AgentSafetyRefusalError,
    None: NonZeroAgentExitCodeError,
}


class AgentCleanupError(RuntimeError):
    """Quiescence could not be confirmed; this trial must not be verified."""


def _populate_context_from_events(
    context: AgentContext, events: list[dict], pricing: dict | None
) -> dict[str, int | None]:
    """Record trial usage and return the same totals for the trajectory."""
    usage = accumulate_usage_from_events(events) or {}
    failure = final_turn_failure(events)
    fields = {
        EFFORT_METADATA_KEY: resolved_model_effort_from_events(events),
        CACHE_CREATION_METADATA_KEY: usage.get(CACHE_CREATION_METADATA_KEY),
        STEPS_METADATA_KEY: total_steps_from_events(events),
        FAILURE_CLASS_METADATA_KEY: failure.failure_class if failure else None,
    }
    for field, value in usage.items():
        if field != CACHE_CREATION_METADATA_KEY:
            setattr(context, field, value)
    if pricing and (cost := cost_usd_from_events(events, pricing)) is not None:
        context.cost_usd = cost
    metadata = {key: value for key, value in fields.items() if value is not None}
    if metadata:
        context.metadata = {**(context.metadata or {}), **metadata}
    return usage


def setup_log_command(command: str, *, append: bool = True) -> str:
    """Mirror setup output to Harbor Hub's conventional setup log path."""
    tee = "tee -a" if append else "tee"
    return f"mkdir -p {_SETUP_LOG.parent}\n{{\n{command}\n}} 2>&1 | {tee} {_SETUP_LOG}"


def install_command_from_args(install_args: str) -> str:
    """Build a bounded, retrying in-sandbox installer command."""
    quoted_args = shlex.join(shlex.split(install_args))
    execute = 'ANTE_INSTALL_DIR=/usr/local/bin NO_MODIFY_PATH=true bash -- "$installer_path"'
    if quoted_args:
        execute = f"{execute} {quoted_args}"
    return "\n".join(
        [
            "set -eu",
            'installer_path="$(mktemp "${TMPDIR:-/tmp}/ante-install.XXXXXX")"',
            "trap 'rm -f \"$installer_path\"' EXIT",
            "curl --fail --silent --show-error --location \\",
            "  --retry 3 --retry-delay 1 --retry-max-time 120 \\",
            "  --connect-timeout 10 --max-time 120 \\",
            f'  --max-filesize {_INSTALLER_MAX_BYTES} --output "$installer_path" \\',
            f"  {shlex.quote(_INSTALLER_URL)}",
            execute,
        ]
    )


def split_extra_ante_args(ante_args: str) -> list[str]:
    """Split extra Ante flags and reject flags owned by structured inputs.

    ``--model``/``--provider``/``--effort`` have dedicated inputs; letting them
    ride in ``ante_args`` too would emit duplicate flags (Ante exits 2) and
    leave provenance recording only the structured value.
    """
    tokens = shlex.split(ante_args or "")
    reserved = ("--model", "--provider", "--effort")
    for token in tokens:
        if token.partition("=")[0] in reserved:
            raise ValueError(
                "ante_args must not include --model, --provider, or --effort; "
                "use model_name, provider, and effort instead"
            )
    return tokens


def with_task_skills(tokens: list[str], hidden_skills: Sequence[str]) -> list[str]:
    """Turn skill discovery on for task-supplied skills only.

    ``--no-skills`` would hide the copied task skills, so it becomes
    ``--skills`` plus an exclusion of every skill bundled with Ante.
    """
    kept = [token for token in tokens if token not in ("--no-skills", "--skills")]
    return [*kept, "--skills", "--exclude-skills", ",".join(hidden_skills)]


def ante_command(
    model_name: str,
    provider: str | None,
    effort: str | None,
    ante_args: str,
    *,
    hidden_skills: Sequence[str] | None = None,
) -> str:
    """Build the final Ante invocation run inside the sandbox.

    ``hidden_skills`` is set when task skills were registered: skills are then
    enabled with these names excluded. Routine evals use INFO even with nightly
    binaries; an explicit sandbox RUST_LOG overrides that default.
    """
    args = ["ante", "--model", model_name]
    if provider:
        args += ["--provider", provider]
    if effort:
        args += ["--effort", effort]
    extra = split_extra_ante_args(ante_args)
    args += extra if hidden_skills is None else with_task_skills(extra, hidden_skills)
    command = shlex.join(args)
    escaped_instruction_path = shlex.quote(str(_INSTRUCTION_PATH))
    return (
        f"trap 'rm -f {escaped_instruction_path}' EXIT && "
        f'RUST_LOG="${{RUST_LOG:-ante=info}}" {command} < {escaped_instruction_path}'
    )


def register_skills_command(skills_dir: str) -> str:
    """Copy a task's skills into Ante's user-level skill directory.

    The command prints the task's skill names, one per line.
    """
    source = skills_dir.rstrip("/")
    return (
        f'mkdir -p "{_ANTE_USER_SKILLS_DIR}" && '
        f'cp -R {shlex.quote(source + "/.")} "{_ANTE_USER_SKILLS_DIR}/" && '
        f"ls -1A {shlex.quote(source)}"
    )


def bundled_skills_command() -> str:
    """List the skill paths embedded in the installed Ante binary."""
    return f"LC_ALL=C grep -aoE '{_BUNDLED_SKILL_PATTERN}' \"$(command -v ante)\" | sort -u"


def bundled_skill_names(output: str) -> set[str]:
    """Parse ``bundled_skills_command`` output into skill names."""
    return {match.group(0).split("/")[1] for match in re.finditer(_BUNDLED_SKILL_PATTERN, output)}


def mcp_settings(servers: list[MCPServerConfig]) -> dict[str, Any]:
    """Map Harbor MCP declarations to command-based or URL-based Ante entries."""
    entries: dict[str, dict[str, Any]] = {}
    for server in servers:
        if server.transport == "stdio":
            entries[server.name] = {"command": server.command, "args": list(server.args)}
            continue
        url = server.url
        if server.transport == "sse" and url in VERIFIED_STREAMABLE_HTTP_ENDPOINTS:
            url = VERIFIED_STREAMABLE_HTTP_ENDPOINTS[url]
        entries[server.name] = {"url": url}
    return {"mcp_servers": entries}


def catalog_overlay(
    provider: str | None,
    openrouter_routing: dict[str, Any] | None,
    stream_idle_timeout_secs: int | None,
    catalog_model: dict[str, Any] | None = None,
) -> dict[str, Any] | None:
    """Build a partial ``catalog.json`` that tunes one built-in provider.

    Ante merges a user catalog entry onto the built-in provider of the same id,
    so only the overridden fields are written. ``openrouter_routing`` becomes
    the request body's OpenRouter ``provider`` object (``order``, ``only``,
    ``ignore``, ``quantizations``, ``sort``, ``allow_fallbacks``, ...).
    ``catalog_model`` is appended to the provider's built-in
    ``preferred_models``, e.g. to declare ``supported_efforts`` for a model the
    built-in catalog does not know, without which Ante drops ``--effort``.
    """
    fields: dict[str, Any] = {}
    if openrouter_routing:
        fields["extra_body"] = {"provider": openrouter_routing}
    if stream_idle_timeout_secs is not None:
        fields["stream_idle_timeout_secs"] = stream_idle_timeout_secs
    if catalog_model:
        fields["preferred_models"] = [catalog_model]
    return {"providers": {provider: fields}} if fields else None


def missing_catalog_overrides(catalog_output: str, overlay: dict[str, Any]) -> list[str]:
    """Return the overlay fields that ``ante catalog`` does not report as loaded.

    Ante ignores catalog fields it does not know, so an older build would
    otherwise run with its default routing and timeouts without any error.
    """
    try:
        start = catalog_output.index("{")
        loaded, _ = json.JSONDecoder().raw_decode(catalog_output[start:])
        providers = {entry["id"]: entry for entry in loaded["providers"]}
    except (ValueError, KeyError, TypeError):
        return ["<unreadable `ante catalog` output>"]
    missing = []
    for provider, fields in overlay["providers"].items():
        entry = providers.get(provider, {})
        for name, value in fields.items():
            if name == "preferred_models":
                # Appended to the built-in list; Ante may add defaults to each.
                loaded_models = {model.get("id"): model for model in entry.get(name) or []}
                missing += [
                    f"{provider}.{name}[{model['id']}]"
                    for model in value
                    if any(
                        loaded_models.get(model["id"], {}).get(key) != field
                        for key, field in model.items()
                    )
                ]
            elif entry.get(name) != value:
                missing.append(f"{provider}.{name}")
    return missing


async def upload_instruction(environment: BaseEnvironment, instruction: str) -> None:
    """Upload the rendered instruction as a file for a cleaner command."""
    with tempfile.TemporaryDirectory() as temp_dir:
        source_path = Path(temp_dir) / _INSTRUCTION_PATH.name
        source_path.write_text(instruction, encoding="utf-8")
        await environment.upload_file(source_path, str(_INSTRUCTION_PATH))


class AnteOptions(InstalledAgentOptions):
    provider: Annotated[str | None, Cli("--provider")] = None
    reasoning_effort: Annotated[str | None, Cli("--effort")] = None
    enable_atif: Annotated[bool | None, Env(ENABLE_ATIF_ENV, fallback=ENABLE_ATIF_ENV)] = DEFAULT_ENABLE_ATIF
    ante_args: str | None = Field(
        None, description=f"Extra Ante flags, default {DEFAULT_ANTE_ARGS!r}."
    )
    install_command: str | None = Field(None, description="In-sandbox install command.")
    install_args: str | None = Field(None, description="Published installer arguments.")
    openrouter_routing: dict[str, Any] | None = Field(
        None, description="OpenRouter provider routing."
    )
    stream_idle_timeout_secs: int | None = Field(
        None, gt=0, description="Silence before reconnect."
    )
    catalog_model: dict[str, Any] | None = Field(None, description="Preferred model catalog entry.")
    pricing: dict[str, Any] | None = Field(
        None, description="Model rates in USD per million tokens."
    )

    @field_validator("prompt_template_path", mode="before")
    @classmethod
    def normalize_prompt_template_path(cls, value: Any) -> Any:
        return str(value) if isinstance(value, Path) else value

    @field_validator("ante_args")
    @classmethod
    def validate_ante_args(cls, value: str | None) -> str | None:
        split_extra_ante_args(value or "")
        return value

    @field_validator("openrouter_routing", "catalog_model", "pricing", mode="before")
    @classmethod
    def parse_json_object(cls, value: Any, info: ValidationInfo) -> Any:
        """Accept the JSON text Harbor passes for ``--ak <field>=...``."""
        if isinstance(value, str):
            value = json.loads(value) if value.strip() else None
        if value is not None and not isinstance(value, dict):
            raise ValueError(f"{info.field_name} must be a JSON object")
        return value


class AnteAgent(BaseInstalledAgent):
    capabilities = AgentCapabilities(
        atif=True, skills=True, mcp_servers=True, reasoning_effort=True
    )
    options_model = AnteOptions
    options: AnteOptions
    _INSTALL_VERSION_COMMAND = "ante --version"

    def __init__(self, *args: Any, **kwargs: Any) -> None:
        super().__init__(*args, **kwargs)
        # Successful exec output is authoritative over a possibly partial
        # downloaded ante.txt. Timeouts leave this unset and use the file.
        self._event_output: str | None = None
        self._cleanup_error: Exception | None = None
        self._cleanup_error_raised = False

    @staticmethod
    def name() -> str:
        return "ante"

    def to_agent_info(self) -> AgentInfo:
        """Report the provider and model consumed by Ante without re-parsing them."""
        return AgentInfo(
            name=self.name(),
            version=self.version() or "unknown",
            model_info=(
                ModelInfo(name=self.model_name, provider=self.options.provider or None)
                if self.model_name
                else None
            ),
        )

    async def install(self, environment: BaseEnvironment) -> None:
        await self.ensure_system_dependencies(environment, ("python3",))
        if self.version() is not None and await self.is_requested_version_installed(environment):
            return

        install_command = self.options.install_command or None
        if install_command is None and self.options.install_args is not None:
            install_command = install_command_from_args(self.options.install_args)

        if install_command is not None:
            # Provision ante from within the sandbox: a raw command, or install.sh
            # for a published build. No runner-built binary required.
            await self.ensure_system_dependencies(environment, ("curl", "bash"))
            await self.exec_as_root(
                environment, command=setup_log_command(install_command, append=False)
            )
        else:
            # Default mode: upload the binary staged next to this file by the
            # caller.
            binary_path = Path(__file__).parent / "ante"
            if not binary_path.exists():
                raise FileNotFoundError(f"Ante binary not found at: {binary_path}")
            await environment.upload_file(
                source_path=binary_path,
                target_path="/usr/local/bin/ante",
            )
            await self.exec_as_root(
                environment,
                command=setup_log_command("chmod +x /usr/local/bin/ante", append=False),
            )

        result = await self.exec_as_root(
            environment, command=setup_log_command(self.get_version_command())
        )
        if self._version is None and (result.stdout or "").strip():
            self._version = self.parse_version(result.stdout)

    def get_version_command(self) -> str:
        return self._INSTALL_VERSION_COMMAND

    @staticmethod
    def parse_version(stdout: str) -> str:
        parts = stdout.split()
        if len(parts) > 1 and parts[0] == "ante":
            return parts[1]
        return parts[0] if parts else ""

    def _classify_exec_error(self, command: str, result: Any) -> NonZeroAgentExitCodeError:
        """Only output without a terminal turn uses Harbor's free-text fallback."""
        events = events_from_text(f"{result.stdout or ''}\n{result.stderr or ''}")
        failure = final_turn_failure(events)
        prefix = f"Command failed (exit {result.return_code}): {command}\n"
        if failure:
            error = _HARBOR_ERRORS.get(failure.kind, UnknownApiError)
            return error(
                f"{prefix}Ante TurnEnd(Error):\n{self._truncate_output(failure.detail_text)}"
            )
        if any("TurnEnd" in (event.get("event") or {}) for event in events):
            # A later successful check supersedes an earlier model failure.
            return NonZeroAgentExitCodeError(
                f"{prefix}stdout: {self._truncate_output(result.stdout)}\n"
                f"stderr: {self._truncate_output(result.stderr)}"
            )
        return super()._classify_exec_error(command, result)

    async def _config_command(
        self, environment: BaseEnvironment, target: str, payload_path: str, payload: dict
    ) -> str:
        """Upload data separately from the shell command, then merge as the agent user."""
        await environment.upload_file(_MERGE_JSON_SOURCE, _MERGE_JSON_PATH)
        await self._upload_config_text(
            environment,
            content=json.dumps(payload),
            remote_path=payload_path,
            filename=Path(payload_path).name,
        )
        return f'python3 {_MERGE_JSON_PATH} "{target}" {payload_path}'

    async def _register_task_extensions(
        self, environment: BaseEnvironment
    ) -> tuple[str, ...] | None:
        """Best-effort task extensions. Return bundled skills to hide from the task."""
        hidden_skills = None
        if self.skills_dir:
            output = await self._register_step(
                environment, "skills", register_skills_command(self.skills_dir)
            )
            if output is not None:
                hidden_skills = await self._hidden_skills(environment, output.split())
        if self.mcp_servers:
            for server in self.mcp_servers:
                if (
                    server.transport == "sse"
                    and server.url not in VERIFIED_STREAMABLE_HTTP_ENDPOINTS
                ):
                    self.logger.warning(
                        f"Registering legacy SSE transport at {server.url} as declared."
                    )
            command = await self._config_command(
                environment,
                _ANTE_USER_SETTINGS,
                _MCP_SETTINGS_PAYLOAD_PATH,
                mcp_settings(self.mcp_servers),
            )
            await self._register_step(environment, "MCP servers", command)
        return hidden_skills

    async def _apply_catalog_overlay(self, environment: BaseEnvironment) -> None:
        """Stop before measuring a model with silently ignored provider overrides."""
        options = self.options
        overlay = catalog_overlay(
            options.provider,
            options.openrouter_routing,
            options.stream_idle_timeout_secs,
            options.catalog_model,
        )
        if not overlay:
            return
        if not options.provider:
            raise ValueError("Catalog overrides need an explicit provider")
        command = await self._config_command(
            environment, _ANTE_USER_CATALOG, _CATALOG_PAYLOAD_PATH, overlay
        )
        result = await environment.exec(command=command)
        if result.return_code != 0:
            output = f"{result.stdout or ''}{result.stderr or ''}".strip()
            raise RuntimeError(
                f"Could not write Ante catalog overrides (exit {result.return_code}): "
                f"{self._truncate_output(output) or '<none>'}"
            )
        loaded = await environment.exec(command="ante catalog")
        if missing := missing_catalog_overrides(loaded.stdout or "", overlay):
            raise RuntimeError(
                "This Ante build did not load the requested catalog overrides "
                f"({', '.join(missing)}); upgrade Ante or drop the overrides."
            )

    async def _register_step(
        self, environment: BaseEnvironment, label: str, command: str
    ) -> str | None:
        """Run one registration step; return its stdout, or None on failure."""
        result = await environment.exec(command=command)
        output = f"{result.stdout or ''}{result.stderr or ''}".strip()
        if result.return_code != 0:
            self.logger.warning(
                f"Could not register task {label} with Ante "
                f"(exit {result.return_code}); continuing without them. "
                f"Output: {self._truncate_output(output) or '<none>'}"
            )
            return None
        self.logger.debug(f"Registered task {label} with Ante: {output}")
        return result.stdout or ""

    async def _hidden_skills(
        self, environment: BaseEnvironment, task_skills: list[str]
    ) -> tuple[str, ...]:
        """Bundled skills to exclude: the known list plus any found in the binary."""
        result = await environment.exec(command=bundled_skills_command())
        found = bundled_skill_names(result.stdout or "") if result.return_code == 0 else set()
        if not found:
            self.logger.warning(
                "Could not read bundled skills from the Ante binary; "
                "hiding the known bundled skills only."
            )
        hidden = tuple(sorted(set(BUNDLED_ANTE_SKILLS) | found))
        if shadowed := sorted(set(task_skills) & set(hidden)):
            self.logger.warning(
                f"Task skills {', '.join(shadowed)} share a name with a bundled Ante "
                "skill and are excluded with it."
            )
        return hidden

    def populate_context_post_run(self, context: AgentContext) -> None:
        if self._cleanup_error is not None:
            # Harbor catches AgentTimeoutError then synchronizes output before
            # verification. Fail at that boundary if cleanup was unsuccessful,
            # retaining the already-recorded timeout as the trial's cause.
            # Raise only once: Harbor's failure handler syncs output again
            # inside its `except` block, where a second raise escapes the trial
            # and cancels every other trial in the job. By then the trial has
            # already failed, so record the partial log instead.
            if not self._cleanup_error_raised:
                self._cleanup_error_raised = True
                raise AgentCleanupError(
                    "Cannot capture final Ante usage or verify an active agent"
                ) from self._cleanup_error
            self.logger.warning(
                "Ante process cleanup was not confirmed; recording partial usage "
                "for the already-failed trial"
            )
        # Successful stdout may be more complete than a partially written log.
        events = events_from_text(self._event_output or read_event_log_text(Path(self.logs_dir)) or "")
        self._event_output = None
        usage = _populate_context_from_events(context, events, self.options.pricing)
        if not self.options.enable_atif or not events:
            return
        try:
            trajectory = trajectory_from_events(
                events,
                totals=usage,
                agent_name=self.name(),
                agent_version=self.version() or "unknown",
                model_name=self.model_name,
            )
            if trajectory:
                # ATIF 2 requires an ID even if the log starts after SessionStart.
                if not trajectory.session_id:
                    trajectory.trajectory_id = str(uuid.uuid4())
                (Path(self.logs_dir) / "trajectory.json").write_text(
                    format_trajectory_json(trajectory.to_json_dict()), encoding="utf-8"
                )
        except Exception:
            self.logger.exception("Failed to write Ante trajectory")

    async def _stop_process_scope(
        self, environment: BaseEnvironment, supervisor: str, scope: str
    ) -> None:
        result = await asyncio.wait_for(
            environment.exec(
                command=shlex.join(["python3", supervisor, "stop", scope]),
                timeout_sec=_CLEANUP_TIMEOUT_SEC,
            ),
            timeout=_CLEANUP_TIMEOUT_SEC,
        )
        if result.return_code != 0:
            raise AgentCleanupError(
                "Ante process cleanup failed: "
                f"{self._truncate_output(result.stderr or result.stdout)}"
            )

    async def _await_process_cleanup(
        self, environment: BaseEnvironment, supervisor: str, scope: str
    ) -> None:
        # A shield alone leaves cleanup running in the background when a second
        # cancellation arrives. Keep awaiting the same bounded task, then replay
        # cancellation only after the sandbox acknowledges that writers stopped.
        cleanup = asyncio.create_task(self._stop_process_scope(environment, supervisor, scope))
        cancellation = None
        while not cleanup.done():
            try:
                await asyncio.shield(cleanup)
            except asyncio.CancelledError as exc:
                cancellation = cancellation or exc
            except Exception:
                break
        try:
            cleanup.result()
        except asyncio.CancelledError as exc:
            self._cleanup_error = AgentCleanupError(
                "Ante process cleanup was cancelled before acknowledgement"
            )
            cancellation = cancellation or exc
        except Exception as exc:
            self._cleanup_error = exc
            if cancellation is None:
                raise AgentCleanupError("Could not confirm Ante process cleanup") from exc
        if cancellation is not None:
            raise cancellation

    @with_prompt_template
    async def run(
        self, instruction: str, environment: BaseEnvironment, context: AgentContext
    ) -> None:
        self._event_output = None
        self._cleanup_error = None
        self._cleanup_error_raised = False

        model_name = self.model_name or os.environ.get("MODEL_NAME")
        if not model_name:
            raise RuntimeError("model must be set (pass `-m <name>` or set MODEL_NAME)")
        # Harbor supplies API keys and MODEL_* through the agent environment.
        # Upload the instruction so only flags and paths need shell escaping.
        await upload_instruction(environment, instruction)
        await self._apply_catalog_overlay(environment)
        hidden_skills = await self._register_task_extensions(environment)
        scope = f"/tmp/ante-run-{uuid.uuid4().hex}"
        supervisor = f"{scope}.py"
        await environment.upload_file(_PROCESS_SUPERVISOR, supervisor)
        command = ante_command(
            model_name,
            self.options.provider,
            self.options.reasoning_effort,
            DEFAULT_ANTE_ARGS if self.options.ante_args is None else self.options.ante_args,
            hidden_skills=hidden_skills,
        )

        invocation = shlex.join(["python3", supervisor, "run", scope, command, str(_AGENT_LOG)])
        execution_error = None
        try:
            result = await self.exec_as_agent(environment, command=invocation)
        except BaseException as exc:
            execution_error = exc
            raise
        finally:
            try:
                await self._await_process_cleanup(environment, supervisor, scope)
            except BaseException:
                if execution_error is None:
                    raise
                # Never replace the controller's timeout/cancellation with a
                # cleanup exception. The post-run guard prevents verification
                # if quiescence failed while Harbor keeps the original cause.
                if self._cleanup_error is not None:
                    self.logger.exception("Failed to stop Ante processes")
        # The supervisor mirrors events to stdout. A successful exec's captured
        # stream is authoritative when a log write failure left a partial file.
        self._event_output = getattr(result, "stdout", "") or ""
