#!/usr/bin/env python3
"""Convert a mini-swe-agent trajectory into the shared per-instance summary
schema (same fields the daimonos/cursor runners emit), so all three harnesses
can be compared with one script.

Usage: extract_mini.py TRAJ_JSON INSTANCE_ID REPO MODEL OUT_JSON
"""
import json
import sys


def token_count(value, field):
    value = value or 0
    if not isinstance(value, int) or isinstance(value, bool) or value < 0:
        raise ValueError(f"{field} must be a non-negative integer")
    return value


def main():
    traj_path, iid, repo, model, out_path = sys.argv[1:6]
    t = json.load(open(traj_path))
    tot_in = tot_out = cache_write = cache_read = calls = 0
    timestamps = []
    for m in t.get("messages", []):
        extra = m.get("extra") or {}
        if "response" in extra:
            calls += 1
            response = extra.get("response")
            usage = response.get("usage") if isinstance(response, dict) else None
            if not isinstance(usage, dict) or not usage:
                usage = {}

            u = usage
            call_input = token_count(u.get("prompt_tokens"), "prompt_tokens")
            call_output = token_count(
                u.get("completion_tokens"), "completion_tokens"
            )
            prompt_details = u.get("prompt_tokens_details") or {}
            if not isinstance(prompt_details, dict):
                raise ValueError("prompt_tokens_details must be an object")
            call_cache_write = token_count(
                prompt_details.get("cache_write_tokens"), "cache_write_tokens"
            )
            call_cache_read = token_count(
                prompt_details.get("cached_tokens"), "cached_tokens"
            )
            if call_cache_write + call_cache_read > call_input:
                raise ValueError(
                    "cache token subsets exceed prompt_tokens "
                    f"on generation {calls}"
                )
            tot_in += call_input
            tot_out += call_output
            cache_write += call_cache_write
            cache_read += call_cache_read
        if "timestamp" in extra:
            timestamps.append(extra["timestamp"])
    wall_ms = int((max(timestamps) - min(timestamps)) * 1000) if len(timestamps) > 1 else 0
    exit_status = (t.get("info") or {}).get("exit_status")
    fresh_input = max(0, tot_in - cache_write - cache_read)
    summary = {
        "task_id": iid,
        "task_name": repo,
        "runtime": "mini-swe-agent",
        "canon_model": model,
        "model_slug": model,
        "wall_ms": wall_ms,
        "input": fresh_input,
        "cache_write": cache_write,
        "cache_read": cache_read,
        "output": tot_out,
        "total_tokens": tot_in + tot_out,
        "prompt_tokens": tot_in,
        "fresh_input_tokens": fresh_input,
        "mean_prompt_tokens_per_call": tot_in / calls if calls else None,
        "mean_cache_read_per_call": cache_read / calls if calls else None,
        "cache_hit_ratio": cache_read / tot_in if tot_in else None,
        "llm_calls": calls,
        "exit_code": 0 if exit_status == "Submitted" else 1,
        "is_error": exit_status != "Submitted",
        "success": exit_status == "Submitted",
        "swebench_instance_id": iid,
    }
    with open(out_path, "w") as f:
        json.dump(summary, f, indent=2)
    print(f"       tokens: {tot_in + tot_out:,} (in:{tot_in:,} out:{tot_out:,}) | "
          f"llm-calls:{calls} | exit:{exit_status}")


if __name__ == "__main__":
    main()
