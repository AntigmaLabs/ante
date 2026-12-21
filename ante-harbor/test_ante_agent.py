"""Exercise Ante through Harbor's installation, run and capture hooks."""

from __future__ import annotations

import asyncio
import json
import os
import shlex
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest import mock

import ante_agent
import ante_events
from ante_agent import AnteAgent
from harbor.agents.installed import base
from harbor.environments.docker.docker import DockerEnvironment
from harbor.models.agent.context import AgentContext
from harbor.models.task.config import MCPServerConfig


def result(stdout="", *, code=0, stderr=""):
    return SimpleNamespace(return_code=code, stdout=stdout, stderr=stderr)


class Environment:
    """Keep uploaded content alive and reject unexpected sandbox calls."""

    default_user = None

    def __init__(self, *replies):
        self.uploads = {}
        self.commands = []
        self.replies = iter(replies)

    async def exec(self, command, **kwargs):
        self.commands.append(command)
        reply = next(self.replies, None)
        if reply is None:
            raise AssertionError(f"unexpected sandbox command: {command}")
        if isinstance(reply, BaseException):
            raise reply
        return reply

    async def upload_file(self, source_path, target_path):
        self.uploads[target_path] = Path(source_path).read_bytes()


class AdapterTests(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.env = dict(os.environ, HOME=str(self.root), PATH=f"{self.root}:{os.environ['PATH']}")

    def agent(self, **options):
        return AnteAgent(logs_dir=self.root, **options)

    def executable(self, name, body):
        path = self.root / name
        path.write_text("#!/bin/bash\n" + body)
        path.chmod(0o755)

    def shell(self, command, **env):
        return subprocess.run(
            ["bash", "-c", command],
            env={**self.env, **env},
            capture_output=True,
            text=True,
            timeout=5,
        )

    async def test_stream_collector_preserves_long_record_and_unterminated_tail(self):
        process = await asyncio.create_subprocess_exec(
            sys.executable,
            "-c",
            "print('x' * 204800); print('tail', end='')",
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.STDOUT,
        )
        output = []

        async def collect(line, stream):
            output.append((line, stream))

        capture = await DockerEnvironment._collect_streamed_output(
            process, timeout_sec=5, on_output=collect
        )
        line = "x" * 204800 + "\n"
        self.assertEqual(output, [(line, "stdout"), ("tail", "stdout")])
        self.assertEqual(capture.stdout, line + "tail")
        self.assertEqual(capture.return_code, 0)

    async def test_install_reuses_requested_version_or_installs_and_records_it(self):
        version = result("ante 1.2.3\n")
        cases = (
            ({"version": "1.2.3"}, None),
            ({"install_args": "nightly"}, "download.ante.run/install.sh"),
            ({"install_command": "custom install"}, "custom install"),
        )
        for options, command in cases:
            with self.subTest(options=options):
                agent = self.agent(**options)
                env = Environment(result(), version) if command else Environment(version)
                agent.ensure_system_dependencies = mock.AsyncMock()
                await agent.install(env)
                dependencies = [mock.call(env, ("python3",))]
                if command:
                    dependencies.append(mock.call(env, ("curl", "bash")))
                    self.assertIn(command, env.commands[0])
                    self.assertIn("tee /logs/agent/setup/stdout.txt", env.commands[0])
                    self.assertIn("tee -a", env.commands[1])
                else:
                    self.assertEqual(env.commands, ["ante --version"])
                self.assertEqual(agent.ensure_system_dependencies.await_args_list, dependencies)
                self.assertIn("ante --version", env.commands[-1])
                self.assertEqual(agent.version(), "1.2.3")
                self.assertFalse(env.uploads)

    async def test_default_install_uses_staged_binary(self):
        binary = self.root / "ante"
        binary.write_bytes(b"\x7fELF\xff")
        agent = self.agent()
        agent.ensure_system_dependencies = mock.AsyncMock()
        env = Environment(result(), result("ante 1.0"))
        with mock.patch.object(ante_agent, "__file__", str(self.root / "ante_agent.py")):
            await agent.install(env)
        self.assertEqual(env.uploads, {"/usr/local/bin/ante": binary.read_bytes()})
        self.assertIn("chmod +x /usr/local/bin/ante", env.commands[0])
        self.assertEqual(agent.version(), "1.0")

    def test_installer_download_is_bounded_and_only_complete_scripts_run(self):
        self.executable(
            "curl",
            """
while [ "$1" != --output ]; do shift; done
echo 'printf "%s" "$1" > "$HOME/executed"' > "$2"
exit "$CURL_EXIT"
""",
        )
        argument = "manifest with spaces; exit 9"
        command = ante_agent.install_command_from_args(shlex.quote(argument))
        for flag in ("--retry 3", "--max-time 120", "--max-filesize 1048576"):
            self.assertIn(flag, command)
        for code in (18, 0):
            with self.subTest(code=code):
                run = self.shell(command, TMPDIR=str(self.root), CURL_EXIT=str(code))
                self.assertEqual(run.returncode, code, run.stderr)
                self.assertFalse(list(self.root.glob("ante-install.*")))
                marker = self.root / "executed"
                if code:
                    self.assertFalse(marker.exists())
                else:
                    self.assertEqual(marker.read_text(), argument)

    def test_preflight_and_runtime_options(self):
        template = self.root / "prompt.j2"
        options = dict(
            provider="openrouter",
            reasoning_effort="high",
            prompt_template_path=template,
            enable_atif="true",
            ante_args="--yolo --check",
            install_args="nightly",
        )
        AnteAgent.preflight(options)
        agent = self.agent(**options)
        self.assertEqual(agent.options.prompt_template_path, str(template))
        self.assertTrue(agent.options.enable_atif)
        for key in ("atif", "skills", "mcp_servers", "reasoning_effort"):
            self.assertTrue(getattr(agent.capabilities, key))
        self.assertFalse(AnteAgent.options_schema()["additionalProperties"])
        for flag in ("--provider openrouter", "--effort high"):
            self.assertIn(flag, agent.build_cli_flags())
        for provider, model in (("openrouter", "deepseek/v4"), ("deepseek", "v4")):
            info = self.agent(provider=provider, model_name=model).to_agent_info().model_info
            self.assertEqual((info.provider, info.name), (provider, model))

    def test_reject_unknown_reserved_and_malformed_options(self):
        for options in (
            {"enable_attif": True},
            {"enable_atif": "sometimes"},
            {"install_args": []},
            {"ante_args": "--model duplicate"},
            {"ante_args": "--provider=duplicate"},
            {"ante_args": "--effort high"},
            {"ante_args": "--flag 'unterminated"},
            {"openrouter_routing": "{bad"},
            {"catalog_model": "[]"},
            {"pricing": "[1, 2]"},
            {"stream_idle_timeout_secs": 0},
        ):
            with self.subTest(options=options), self.assertRaises(ValueError):
                AnteAgent.preflight(options)

    def test_atif_precedence(self):
        with mock.patch.dict(os.environ, clear=True):
            self.assertTrue(self.agent().options.enable_atif)
        with mock.patch.dict(os.environ, {"ANTE_ENABLE_ATIF": "true"}):
            off = {"ANTE_ENABLE_ATIF": "false"}
            self.assertTrue(self.agent().options.enable_atif)
            self.assertFalse(self.agent(extra_env=off).options.enable_atif)
            self.assertTrue(self.agent(extra_env=off, enable_atif=True).options.enable_atif)
            self.assertFalse(self.agent(enable_atif=False).options.enable_atif)

    async def test_run_uploads_prompt_and_uses_structured_flags(self):
        prompt = "do 'the' task\nwith $SHELL && pipes | untouched"
        for extra, expected in (
            (None, " --yolo --output-format json --no-session-save --no-skills"),
            ("", ""),
            ("--check", " --check"),
        ):
            with self.subTest(extra=extra):
                agent = self.agent(
                    model_name="test/model",
                    provider="openrouter",
                    reasoning_effort="high",
                    ante_args=extra,
                )
                env = Environment(result(), result())
                await agent.run(prompt, env, AgentContext())
                self.assertEqual(env.uploads["/tmp/instruction.md"], prompt.encode())
                launch, stop = env.commands
                self.assertIn(
                    f"ante --model test/model --provider openrouter --effort high{expected}"
                    " < /tmp/instruction.md",
                    launch,
                )
                self.assertNotIn(prompt, launch)
                self.assertIn(" stop ", stop)

    def test_command_preserves_exit_status_log_override_and_stdin(self):
        self.executable("ante", 'cat; echo "$RUST_LOG" >&2; exit "$ANTE_EXIT"')
        path = self.root / "instruction.md"
        with mock.patch.object(ante_agent, "_INSTRUCTION_PATH", path):
            command = ante_agent.ante_command("model", None, None, "")
        for code, log in ((0, ""), (1, "ante=trace,reqwest=warn")):
            path.write_text("input")
            run = self.shell(command, ANTE_EXIT=str(code), RUST_LOG=log)
            self.assertEqual(run.returncode, code)
            self.assertEqual(run.stdout, "input")
            self.assertEqual(run.stderr.strip(), log or "ante=info")
            self.assertFalse(path.exists())

    def run_uploaded_config(self, env, command, filename):
        # Execute the actual uploaded helper against an existing sandbox home.
        for target, content in env.uploads.items():
            (self.root / Path(target).name).write_bytes(content)
        target = self.root / ".ante" / filename
        target.parent.mkdir(exist_ok=True)
        target.write_text('{"existing": 1}')
        run = self.shell(command.replace("/installed-agent", str(self.root)))
        self.assertEqual(run.returncode, 0, run.stderr)
        data = json.loads(target.read_text())
        self.assertEqual(data.pop("existing"), 1)
        return data

    async def test_mcp_and_task_skills(self):
        servers = [
            MCPServerConfig(name="pw", transport="sse", url="http://playwright-mcp:3080/sse"),
            MCPServerConfig(name="other", transport="sse", url="http://playwright-mcp:3081/sse"),
            MCPServerConfig(name="remote", transport="http", url="http://mcp:3080/mcp"),
            MCPServerConfig(name="local", transport="stdio", command="srv", args=["--x"]),
        ]
        source = self.root / "task skills"
        (source / "lint").mkdir(parents=True)
        (source / "lint" / "SKILL.md").write_text("Lint")
        agent = self.agent(skills_dir=str(source), mcp_servers=servers)
        env = Environment(result("lint\ntmux"), result("skills/new-skill/SKILL.md"), result())
        with self.assertLogs(agent.logger, level="WARNING") as logs:
            hidden = await agent._register_task_extensions(env)
        self.assertIn("tmux", str(logs.output))
        self.assertIn("legacy SSE", str(logs.output))
        copy_skills, discover, merge = env.commands
        self.assertEqual(self.shell(copy_skills).stdout.strip(), "lint")
        self.assertTrue((self.root / ".ante/skills/lint/SKILL.md").is_file())
        self.executable("ante", "# skills/new-skill/SKILL.md")
        self.assertIn("skills/new-skill/SKILL.md", self.shell(discover).stdout)
        self.assertEqual(set(hidden), {*ante_agent.BUNDLED_ANTE_SKILLS, "new-skill"})
        command = ante_agent.ante_command("m", None, None, "--no-skills", hidden_skills=hidden)
        self.assertNotIn("--no-skills", command)
        self.assertIn("--skills --exclude-skills " + ",".join(hidden), command)
        self.assertEqual(
            self.run_uploaded_config(env, merge, "settings.json")["mcp_servers"],
            {
                "pw": {"url": "http://playwright-mcp:3080/mcp"},
                "other": {"url": "http://playwright-mcp:3081/sse"},
                "remote": {"url": "http://mcp:3080/mcp"},
                "local": {"command": "srv", "args": ["--x"]},
            },
        )

    async def test_missing_task_skills_leave_discovery_off(self):
        agent = self.agent(skills_dir="/missing")
        with self.assertLogs(agent.logger, level="WARNING"):
            hidden = await agent._register_task_extensions(Environment(result(code=1)))
        self.assertIsNone(hidden)

    async def test_catalog_overrides_are_merged_and_verified(self):
        routing = {"order": ["xiaomi"], "allow_fallbacks": False}
        model = {"id": "test", "supported_efforts": ["high"]}
        overrides = {
            "extra_body": {"provider": routing},
            "stream_idle_timeout_secs": 300,
            "preferred_models": [model],
        }
        loaded = {
            "id": "openrouter",
            **overrides,
            "preferred_models": [{"id": "other"}, {**model, "support_vision": True}],
        }
        agent = self.agent(
            provider="openrouter",
            openrouter_routing=json.dumps(routing),
            stream_idle_timeout_secs=300,
            catalog_model=model,
        )
        env = Environment(result(), result(json.dumps({"providers": [loaded]}) + "\n## Warnings"))
        await agent._apply_catalog_overlay(env)
        merge, check = env.commands
        self.assertEqual(check, "ante catalog")
        self.assertEqual(
            self.run_uploaded_config(env, merge, "catalog.json"),
            {"providers": {"openrouter": overrides}},
        )
        for scenario in (
            Environment(result(code=1)),
            Environment(result(), result("bad catalog")),
            Environment(result(), result('{"providers": []}')),
        ):
            with self.assertRaises(RuntimeError):
                await agent._apply_catalog_overlay(scenario)
        with self.assertRaisesRegex(ValueError, "explicit provider"):
            await self.agent(stream_idle_timeout_secs=300)._apply_catalog_overlay(Environment())

    def test_error_kind_controls_both_harbor_and_archived_diagnostics(self):
        cases = {
            "rate_limited": base.ApiRateLimitError,
            "overloaded": base.ApiOverloadedError,
            "server_error": base.ApiInternalServerError,
            "transport": base.NetworkConnectionError,
            "unexpected_eof": base.ApiConnectionClosedError,
            "quota": base.ApiUsageLimitError,
            "auth": base.AgentAuthenticationError,
            "oauth": base.AgentAuthenticationError,
            "context_overflow": base.ContextWindowExceededError,
            "content_policy": base.AgentSafetyRefusalError,
            "timeout": base.UnknownApiError,
            "invalid_request": base.UnknownApiError,
            "malformed_response": base.UnknownApiError,
            "forbidden": base.UnknownApiError,
            "future_kind": base.UnknownApiError,
        }
        agent = self.agent()
        for kind, expected in cases.items():
            with self.subTest(kind=kind):
                error = {"kind": kind, "details": ["sensitive diagnostic"]}
                event = {"event": {"TurnEnd": {"status": {"Error": error}}}}
                output = json.dumps(event)
                exc = agent._classify_exec_error("ante", result(output, code=1))
                self.assertIs(type(exc), expected)
                self.assertIn("sensitive diagnostic", str(exc))
                agent._event_output = output
                context = AgentContext()
                agent.populate_context_post_run(context)
                label = kind if kind in ("timeout", "rate_limited") else "model_error"
                self.assertEqual(context.metadata, {"failure_class": label})

    def test_recovered_turn_blocks_free_text_fallback(self):
        agent = self.agent()
        failed = {"Error": {"kind": "rate_limited", "headline": "rate limited"}}
        events = [{"event": {"TurnEnd": {"status": status}}} for status in (failed, "Completed")]
        self.assertIsNone(ante_events.final_turn_failure(events))
        output = "\n".join(map(json.dumps, events))
        exc = agent._classify_exec_error("ante", result(output, code=1))
        self.assertIs(type(exc), base.NonZeroAgentExitCodeError)
        for text, expected in (
            ("curl: (6) Could not resolve host: download.ante.run", base.NetworkConnectionError),
            ("prompt is too long: 210000 tokens > 200000 maximum", base.ContextWindowExceededError),
            ("fixture says HTTP 429 and timeout", base.NonZeroAgentExitCodeError),
        ):
            self.assertIs(type(agent._classify_exec_error("ante", result(text, code=1))), expected)

    async def test_controller_exceptions_bypass_classification(self):
        for error in (asyncio.TimeoutError(), asyncio.CancelledError()):
            with self.assertRaises(type(error)):
                await self.agent().exec_as_agent(Environment(error), command="ante")

    def test_stdout_beats_partial_log_and_atif_is_optional(self):
        usage = dict(input_tokens=100, cache_read_tokens=10, cache_write_tokens=5, output_tokens=20)
        events = [
            {"SessionStart": {"model": {"id": "deepseek/test", "effort": "xhigh"}}},
            {"CompactEnd": {"summary": "folded"}},
            {"UsageUpdate": {"usage": {"input_tokens": 10, "output_tokens": 2}}},
            {"AgentMessage": "done"},
            {"UsageUpdate": {"usage": usage}},
            {"TurnEnd": {"steps": 1}},
            {"TurnEnd": {"steps": 2}},
        ]
        output = "\n".join(json.dumps({"event": e}) for e in events)
        pricing = {
            "input": 1,
            "output": 2,
            "pricing_overrides": [
                {
                    "min_prompt_tokens": 50,
                    "input": 5,
                    "output": 10,
                    "cache_read": 0.5,
                    "cache_write": 6.25,
                }
            ],
        }
        trajectory = self.root / "trajectory.json"
        for atif in (False, True):
            agent = self.agent(enable_atif=atif, pricing=json.dumps(pricing))
            (self.root / "ante.txt").write_text(output.splitlines()[0])
            agent._event_output = output
            context = AgentContext()
            agent.populate_context_post_run(context)
            self.assertIsNone(agent._event_output)
            self.assertEqual(
                context.metadata, {"effort": "xhigh", "n_cache_creation_tokens": 5, "steps": 3}
            )
            self.assertEqual(
                (context.n_input_tokens, context.n_output_tokens, context.n_cache_tokens),
                (110, 22, 10),
            )
            # Compaction is priced separately at the lower prompt tier.
            self.assertAlmostEqual(context.cost_usd, (14 + 661.25) / 1_000_000)
            self.assertEqual(trajectory.exists(), atif)
        data = json.loads(trajectory.read_text())
        self.assertEqual(data["schema_version"], "ATIF-v1.8")
        self.assertTrue(data["trajectory_id"])
        self.assertNotIn("session_id", data)
        self.assertEqual(data["final_metrics"]["total_prompt_tokens"], context.n_input_tokens)
        self.assertEqual(data["final_metrics"]["extra"]["total_cache_creation_tokens"], 5)
        self.assertEqual(data["agent"]["extra"]["developer"], "Antigma Labs")
        self.assertEqual([step["message"] for step in data["steps"]], ["done"])
