"""Replay Ante event streams through Harbor's real ATIF models."""

from __future__ import annotations

import base64
import hashlib
import itertools
import json
import unittest
from pathlib import Path

import ante_events as events


def event(name, data):
    return {"event": {name: data}}


def usage(**tokens):
    return event("UsageUpdate", {"usage": tokens})


def fixture(name):
    text = (Path(__file__).parent / "fixtures" / name).read_text()
    return events.events_from_text(text)


def trajectory(stream):
    return events.trajectory_from_events(
        iter(stream),
        totals=events.accumulate_usage_from_events(stream) or {},
        agent_name="ante",
        agent_version="1.2.3",
        model_name="fallback",
    )


class EventStreamTests(unittest.TestCase):
    def test_physical_jsonl_records_and_typed_image_redaction(self):
        blob = base64.b64encode(b"image data").decode()
        prefix = "diagnostic\r\n{malformed\n[1,2]\n"
        cases = itertools.product(("\u0085", "\u2028", "\u2029"), ("\n", "\r\n", ""), (False, True))
        for separator, ending, reverse in cases:
            with self.subTest(separator=repr(separator), ending=repr(ending), reverse=reverse):
                fields = [
                    ("text", f"before{separator}after"),
                    ("image", {"mime_type": "image/png", "base64_data": blob}),
                ]
                payload = dict(reversed(fields) if reverse else fields)
                end = {
                    "tool_use_id": "id",
                    "status": "Completed",
                    "result_json": payload,
                    "untyped": {"data": blob},
                    "malformed": {"mime_type": "image/png", "data": "!bad!"},
                }
                stream = [event("ToolStart", {"id": "id", "name": "Read"}), event("ToolEnd", end)]
                text = (
                    prefix + "\r\n".join(json.dumps(e, ensure_ascii=False) for e in stream) + ending
                )
                parsed = events.events_from_text(text)
                self.assertEqual(parsed, stream)
                result = trajectory(parsed).steps[0].observation.results[0]
                self.assertEqual(json.loads(result.content), payload)
                scrubbed, count = events.redact_event_log_text(text)
                self.assertEqual(count, 1)
                self.assertTrue(scrubbed.startswith(prefix))
                self.assertEqual(scrubbed[len(scrubbed.rstrip("\r\n")) :], ending)
                payload["image"]["base64_data"] = {
                    "redacted": True,
                    "mime_type": "image/png",
                    "decoded_bytes": 10,
                    "sha256": hashlib.sha256(b"image data").hexdigest(),
                }
                self.assertEqual(events.events_from_text(scrubbed), stream)
        plain = 'diagnostic\r\n{"event":{"Info":"a\u0085b\u2028c\u2029d"}}\r\n{malformed\nlast'
        self.assertEqual(events.redact_event_log_text(plain), (plain, 0))

    def test_tool_stats_count_each_id_once_including_orphaned_results(self):
        stream = [
            event("ToolStart", {"id": "ok", "name": "Read"}),
            event("ToolEnd", {"tool_use_id": "ok", "status": "Completed"}),
            event("ToolStart", {"id": "broken", "malformed_args": {"raw": "{"}}),
            event(
                "ToolEnd",
                {
                    "tool_use_id": "broken",
                    "status": "Failed",
                    "result_json": {"error": "invalid_tool_arguments"},
                },
            ),
            event("ToolStart", {"id": "unnamed", "name": "missing_function_name"}),
            event("ToolEnd", {"tool_use_id": "unnamed", "status": "Failed"}),
            event("ToolEnd", {"tool_use_id": "orphan", "status": "Denied"}),
        ]
        self.assertEqual(
            events.tool_call_stats_from_events(stream), {"total": 4, "errors": 3, "malformed": 2}
        )

    def test_cache_write_aliases_preserve_missing_and_explicit_zero(self):
        stream = [
            usage(input_tokens=10, output_tokens=2, cache_read_tokens=4, cache_creation_tokens=3),
            event("Info", "between requests"),
            usage(input_tokens=7, output_tokens=5, cache_read_tokens=True, cache_write_tokens=2),
        ]
        self.assertEqual(
            events.accumulate_usage_from_events(iter(stream)),
            {
                "n_input_tokens": 17,
                "n_output_tokens": 7,
                "n_cache_tokens": 4,
                "n_cache_creation_tokens": 5,
            },
        )
        for fields, expected in (
            ({"cache_write_tokens": 0, "cache_creation_tokens": 3}, 0),
            ({}, None),
            ({"cache_write_tokens": None}, None),
        ):
            counts = events.accumulate_usage_from_events([usage(input_tokens=10, **fields)])
            self.assertEqual(counts["n_cache_creation_tokens"], expected)

    def test_pricing_applies_prompt_tiers_per_request(self):
        price = {
            "input": 1,
            "output": 2,
            "pricing_overrides": [
                {"utc_days": ["saturday"], "input": 0},
                {"min_prompt_tokens": 1000, "input": 4, "output": 8},
            ],
        }
        stream = [usage(input_tokens=n, output_tokens=10) for n in (1000, 1001)]
        self.assertAlmostEqual(
            events.cost_usd_from_events(stream, price), (1000 + 20 + 1001 * 4 + 80) / 1_000_000
        )
        self.assertIsNone(events.cost_usd_from_events([], price))

    def test_incomplete_steps_exclude_compaction(self):
        stream = [
            event("TurnEnd", {"steps": 2}),
            event("TurnStart", {}),
            usage(input_tokens=10),
            event("CompactEnd", {"summary": "folded"}),
            usage(input_tokens=3),
            usage(input_tokens=6),
        ]
        self.assertEqual(events.total_steps_from_events(stream), 2)
        self.assertEqual(events.incomplete_steps_lower_bound_from_events(stream), 4)
        self.assertIsNone(events.incomplete_steps_lower_bound_from_events(stream[:1]))

    def test_unfinished_agent_does_not_hide_next_turn_without_context(self):
        stream = [
            event("TurnStart", {}),
            usage(input_tokens=10),
            event("ToolStart", {"id": "a", "name": "Agent"}),
            usage(input_tokens=20),
            event("TurnStart", {}),
            usage(input_tokens=30),
        ]
        self.assertEqual(events.incomplete_steps_lower_bound_from_events(stream), 2)
        self.assertEqual([s.metrics.prompt_tokens for s in trajectory(stream).steps], [10, 30])


class TrajectoryTests(unittest.TestCase):
    def test_parallel_agent_usage_counts_toward_totals_only(self):
        stream = [
            event("TurnStart", {}),
            usage(input_tokens=10),
            event("ToolStart", {"id": "a", "name": "Agent"}),
            event("ToolStart", {"id": "b", "name": "Agent"}),
            usage(input_tokens=20),
            event("ToolEnd", {"tool_use_id": "b", "result_json": "second"}),
            usage(input_tokens=30),
            event("ToolEnd", {"tool_use_id": "a", "result_json": "first"}),
            event("AgentMessage", "Done."),
            usage(input_tokens=40),
        ]
        record = trajectory(stream)
        first, last = record.steps
        self.assertEqual([s.metrics.prompt_tokens for s in record.steps], [10, 40])
        self.assertEqual([r.source_call_id for r in first.observation.results], ["a", "b"])
        self.assertEqual(last.message, "Done.")
        self.assertEqual(record.final_metrics.total_prompt_tokens, 100)
        self.assertEqual(record.final_metrics.total_steps, 2)
        self.assertEqual(events.incomplete_steps_lower_bound_from_events(stream[:7]), 1)
        self.assertEqual(events.incomplete_steps_lower_bound_from_events(stream), 2)

    def test_only_successful_compaction_has_its_own_usage(self):
        stream = [
            event("TurnStart", {}),
            event("CompactEnd", {"summary": "folded"}),
            usage(input_tokens=12),
            event("CompactEnd", {"summary": None}),
            usage(input_tokens=7),
            event("ToolStart", {"id": "shell", "name": "Bash"}),
        ]
        record = trajectory(stream)
        (step,) = record.steps
        self.assertEqual(step.metrics.prompt_tokens, 7)
        self.assertEqual(step.tool_calls[0].function_name, "Bash")
        self.assertEqual(record.final_metrics.total_prompt_tokens, 19)
        self.assertEqual(events.incomplete_steps_lower_bound_from_events(stream), 1)

    def test_parallel_tools_follow_invocation_order_and_keep_individual_status(self):
        stream = fixture("ante-parallel-tools.jsonl")
        stream[-1]["event"]["ToolEnd"]["status"] = "Failed"
        forward = trajectory(stream).to_json_dict()
        self.assertEqual(forward, trajectory([*stream[:-2], *reversed(stream[-2:])]).to_json_dict())
        (step,) = forward["steps"]
        self.assertEqual(step["message"], "I’ll inspect the related files.")
        self.assertEqual(step["reasoning_content"], "Inspect all three files in parallel.")
        self.assertEqual(step["llm_call_count"], 1)
        self.assertEqual(step["metrics"]["prompt_tokens"], 120)
        ids = ["tool-a", "tool-b", "tool-c"]
        self.assertEqual([call["tool_call_id"] for call in step["tool_calls"]], ids)
        results = step["observation"]["results"]
        self.assertEqual([r["source_call_id"] for r in results], ids)
        self.assertEqual(
            [r["extra"]["status"] for r in results], ["Completed", "Failed", "Completed"]
        )
        self.assertEqual(results[1]["extra"]["updates"][0]["message"], "reading")

    def test_background_outcomes_follow_launches_across_reused_call_ids(self):
        stream = [
            usage(input_tokens=10),
            event("ToolStart", {"id": "a", "name": "Bash"}),
            event("ToolStart", {"id": "b", "name": "Bash"}),
            event("TaskStart", {"id": "job-1", "tool_use_id": "a"}),
            event("TaskStart", {"id": "job-2", "tool_use_id": "b"}),
            event("ToolUpdate", {"tool_use_id": "a", "message": "starting"}),
            event("ToolEnd", {"tool_use_id": "a", "status": "Completed", "result_json": "started"}),
            event("ToolEnd", {"tool_use_id": "b", "status": "Completed"}),
            usage(input_tokens=20),
            event("ToolStart", {"id": "a", "name": "Read"}),
            event("ToolEnd", {"tool_use_id": "a", "status": "Completed"}),
            event("TaskEnd", {"id": "job-2", "status": "Failed"}),
            event("TaskEnd", {"id": "job-1", "status": "Completed"}),
        ]
        record = trajectory(stream)
        first, second = record.steps
        a, b = first.observation.results
        self.assertEqual(a.content, "started")
        self.assertEqual(a.extra["updates"][0]["message"], "starting")
        self.assertEqual((a.extra["task_id"], a.extra["task_status"]), ("job-1", "Completed"))
        self.assertEqual(
            b.extra, {"status": "Completed", "task_id": "job-2", "task_status": "Failed"}
        )
        self.assertEqual(second.observation.results[0].extra, {"status": "Completed"})
        self.assertEqual(record.final_metrics.total_prompt_tokens, 30)

    def test_agent_task_can_end_before_tool_returns(self):
        stream = [
            event("ToolStart", {"id": "a", "name": "Agent", "args": {"wait": True}}),
            event("TaskStart", {"id": "child", "tool_use_id": "a"}),
            event("TaskEnd", {"id": "child", "status": "Cancelled"}),
            event("ToolEnd", {"tool_use_id": "a", "status": "Completed"}),
        ]
        (result,) = trajectory(stream).steps[0].observation.results
        self.assertEqual(
            result.extra, {"status": "Completed", "task_id": "child", "task_status": "Cancelled"}
        )

    def test_only_matching_task_events_enrich_existing_results(self):
        stream = [
            usage(input_tokens=10),
            event("ToolStart", {"id": "a", "name": "Bash"}),
            event("TaskStart", {"id": "open", "tool_use_id": "a"}),
            event("ToolEnd", {"tool_use_id": "a", "status": "Completed"}),
            event("TaskEnd", {"id": "unrelated", "status": "Failed"}),
            event("ToolStart", {"id": "b", "name": "Bash"}),
            event("ToolEnd", {"tool_use_id": "b", "status": "Completed"}),
            event("TaskStart", {"id": "late", "tool_use_id": "b"}),
            event("ToolStart", {"id": "c", "name": "Agent"}),
            event("TaskStart", {"id": "child", "tool_use_id": "c"}),
            event("TaskEnd", {"id": "child", "status": "Completed"}),
        ]
        (step,) = trajectory(stream).steps
        a, b = step.observation.results
        self.assertEqual(a.extra, {"status": "Completed", "task_id": "open"})
        self.assertEqual(b.extra, {"status": "Completed"})

    def test_real_transcript_preserves_session_tools_and_per_step_usage(self):
        stream = fixture("ante-real-run-slice.jsonl")
        data = trajectory(stream).to_json_dict()
        self.assertEqual(data["schema_version"], "ATIF-v1.8")
        self.assertEqual(data["session_id"], "ses_01KVZXFSW6VPAHNFX50NFN07Q6")
        self.assertEqual(data["agent"]["name"], "ante")
        self.assertEqual(data["agent"]["version"], "1.2.3")
        self.assertEqual(data["agent"]["model_name"], "gpt-5-mini")
        self.assertEqual(
            data["agent"]["extra"],
            {
                "display_name": "Ante",
                "developer": "Antigma Labs",
                "homepage": "https://ante.run",
                "repository": "https://github.com/AntigmaLabs/ante",
                "documentation": "https://docs.antigma.ai/llms.txt",
                "provider_name": "openai",
                "cwd": "/app",
                "permission_mode": "yolo",
            },
        )
        first, second = data["steps"]
        self.assertEqual([first["step_id"], second["step_id"]], [1, 2])
        for step, expected in ((first, (10061, 2084, 9728)), (second, (15832, 382, 13824))):
            self.assertEqual(step["llm_call_count"], 1)
            metrics = step["metrics"]
            self.assertEqual(
                (metrics["prompt_tokens"], metrics["completion_tokens"], metrics["cached_tokens"]),
                expected,
            )
        totals = data["final_metrics"]
        self.assertEqual(
            (
                totals["total_prompt_tokens"],
                totals["total_completion_tokens"],
                totals["total_cached_tokens"],
                totals["total_steps"],
            ),
            (25893, 2466, 23552, 2),
        )
        (call,) = first["tool_calls"]
        self.assertEqual(call["function_name"], "Bash")
        self.assertIn("grpcio==1.73.0", call["arguments"]["command"])
        (result,) = first["observation"]["results"]
        self.assertEqual(result["source_call_id"], call["tool_call_id"])
        self.assertIn("grpcio-1.73.0", result["content"])
        self.assertEqual(len(result["extra"]["updates"]), 2)

    def test_tools_before_usage_and_legacy_stream_without_session_metadata(self):
        stream = [
            event("UserInput", "inspect"),
            event("Thinking", "plan"),
            event("ToolStart", {"id": "a", "name": "Bash", "args": "pwd", "signature": "signed"}),
            event("ToolEnd", {"tool_use_id": "a", "result_json": "done"}),
            usage(input_tokens=100, cache_write_tokens=5),
            event("AgentMessage", "Done."),
            usage(input_tokens=30),
            event("Info", "complete"),
        ]
        record = trajectory(stream)
        user, tool, final, info = record.steps
        self.assertEqual((user.source, user.message), ("user", "inspect"))
        self.assertEqual(tool.tool_calls[0].arguments, {"value": "pwd"})
        self.assertEqual(tool.tool_calls[0].extra, {"signature": "signed"})
        self.assertEqual(tool.metrics.extra, {"cache_creation_tokens": 5})
        self.assertEqual(record.final_metrics.extra, {"total_cache_creation_tokens": 5})
        self.assertEqual((final.message, info.extra), ("Done.", {"ante_event": "Info"}))
        self.assertEqual(record.agent.model_name, "fallback")
        self.assertEqual(record.agent.extra["developer"], "Antigma Labs")
        self.assertNotIn("provider_name", record.agent.extra)
        self.assertIsNone(events.resolved_model_effort_from_events(stream))
        self.assertIsNone(events.total_steps_from_events(stream))
        self.assertIsNone(trajectory([event("SessionStart", {"session_id": "empty"})]))
