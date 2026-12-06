"""Tests for mini-swe-agent SWE-bench summary normalization."""

from __future__ import annotations

import json
import subprocess
import sys
from pathlib import Path

import pytest


SCRIPT = (
    Path(__file__).resolve().parents[1] / "benchmarks" / "swebench" / "extract_mini.py"
)


def _extract(tmp_path, payload):
    trajectory = tmp_path / "trajectory.json"
    output = tmp_path / "summary.json"
    trajectory.write_text(json.dumps(payload))
    subprocess.run(
        [
            sys.executable,
            str(SCRIPT),
            str(trajectory),
            "django__django-11815",
            "django/django",
            "openrouter/anthropic/claude-opus-4.8",
            str(output),
        ],
        check=True,
        capture_output=True,
        text=True,
        timeout=30,
    )
    return json.loads(output.read_text())


def test_extract_mini_rejects_generation_without_usage(tmp_path):
    summary = _extract(
        tmp_path,
        {
            "messages": [
                {
                    "extra": {
                        "response": {
                            "usage": {
                                "prompt_tokens": 100,
                                "completion_tokens": 10,
                                "cost": 0.0125,
                            }
                        }
                    }
                },
                {"extra": {"response": {}}},
            ],
            "info": {"exit_status": "Submitted"},
        },
    )

    assert summary["llm_calls"] == 2


def test_extract_mini_defaults_missing_cache_details_to_fresh_input(tmp_path):
    summary = _extract(
        tmp_path,
        {
            "messages": [
                {
                    "extra": {
                        "response": {
                            "usage": {
                                "prompt_tokens": 100,
                                "completion_tokens": 10,
                                "cost": 0.0125,
                            }
                        }
                    }
                }
            ],
            "info": {},
        },
    )

    assert summary["input"] == 100
    assert summary["cache_write"] == 0
    assert summary["cache_read"] == 0
    assert summary["total_tokens"] == 110


def test_extract_mini_rejects_cache_subsets_larger_than_prompt(tmp_path):
    with pytest.raises(subprocess.CalledProcessError):
        _extract(
            tmp_path,
            {
                "messages": [
                    {
                        "extra": {
                            "response": {
                                "usage": {
                                    "prompt_tokens": 100,
                                    "completion_tokens": 10,
                                    "cost": 0.0125,
                                    "prompt_tokens_details": {
                                        "cache_write_tokens": 60,
                                        "cached_tokens": 50,
                                    },
                                }
                            }
                        }
                    }
                ],
                "info": {},
            },
        )
