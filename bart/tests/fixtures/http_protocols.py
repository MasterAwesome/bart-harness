#!/usr/bin/env python3
import http.server
import json
import os
import pathlib
import subprocess
import sys
import tempfile
import threading

CODE = "print('tool-' + 'ran')"
requests = []


def sse(events):
    return b"".join(b"data: " + json.dumps(event).encode() + b"\n\n" for event in events)


PERSISTENT_ITEMS = [
    {"id": "deadline", "type": "reasoning_deadline", "reason": "activated", "deadline": "2026-12-08T14:00:00Z"},
    {"id": "reminder", "type": "current_time_reminder", "current_time": "2026-12-07T14:00:00Z"},
    {"id": "rs", "type": "reasoning", "summary": [], "encrypted_content": "opaque"},
    {"id": "clock", "type": "clock_call", "call_id": "clock_1"},
    {"id": "time", "type": "clock_call_output", "call_id": "clock_1", "output": "2026-12-07T14:20:00Z"},
]


def responses(called, text, custom, persistent):
    response = {"id": "resp", "object": "response", "created_at": 1, "model": "fixture", "status": "in_progress",
                "error": None, "incomplete_details": None, "output": []}
    if called:
        item = {"id": "msg", "type": "message", "role": "assistant", "status": "completed",
                "content": [{"type": "output_text", "text": text, "annotations": []}]}
        events = [
            {"type": "response.output_item.added", "output_index": 0,
             "item": {**item, "status": "in_progress", "content": []}},
            {"type": "response.content_part.added", "output_index": 0, "item_id": "msg", "content_index": 0,
             "part": {"type": "output_text", "text": "", "annotations": []}},
            {"type": "response.output_text.delta", "output_index": 0, "item_id": "msg", "content_index": 0, "delta": text},
            {"type": "response.output_text.done", "output_index": 0, "item_id": "msg", "content_index": 0, "text": text},
            {"type": "response.content_part.done", "output_index": 0, "item_id": "msg", "content_index": 0,
             "part": item["content"][0]},
            {"type": "response.output_item.done", "output_index": 0, "item": item},
        ]
    elif custom:
        item = {"id": "ct", "type": "custom_tool_call", "status": "completed", "call_id": "call", "name": "python", "input": CODE}
        events = [
            {"type": "response.output_item.added", "output_index": 0, "item": {**item, "status": "in_progress", "input": ""}},
            {"type": "response.custom_tool_call_input.delta", "output_index": 0, "item_id": "ct", "delta": CODE},
            {"type": "response.output_item.done", "output_index": 0, "item": item},
        ]
    else:
        arguments = json.dumps({"code": CODE})
        item = {"id": "fc", "type": "function_call", "status": "completed", "call_id": "call", "name": "python", "arguments": arguments}
        events = [
            {"type": "response.output_item.added", "output_index": 0, "item": {**item, "status": "in_progress", "arguments": ""}},
            {"type": "response.function_call_arguments.delta", "output_index": 0, "item_id": "fc", "delta": arguments},
            {"type": "response.function_call_arguments.done", "output_index": 0, "item_id": "fc", "name": "python", "arguments": arguments},
            {"type": "response.output_item.done", "output_index": 0, "item": item},
        ]
    prefix = PERSISTENT_ITEMS if persistent and not called else []
    if prefix:
        for event in events:
            event["output_index"] += len(prefix)
        events = [{"type": "response.output_item.done", "output_index": i, "item": value}
                  for i, value in enumerate(prefix)] + events
    done = {**response, "status": "completed", "output": [*prefix, item],
            "usage": {"input_tokens": 5, "output_tokens": 2, "total_tokens": 7, "cost_in_usd_ticks": "2500000000"}}
    events = [{"type": "response.created", "response": response}, *events,
              {"type": "response.completed", "response": done}]
    return sse([{**event, "sequence_number": number} for number, event in enumerate(events)])


def chat(called, text):
    def chunk(delta, **extra):
        return {"choices": [{"index": 0, "delta": delta, **extra}]}
    if called:
        events = [chunk({"role": "assistant", "content": text}), chunk({}, finish_reason="stop")]
    else:
        call = {"index": 0, "id": "call", "type": "function", "function": {"name": "python", "arguments": json.dumps({"code": CODE})}}
        call["extra_content"] = {"fixture": {"thought_signature": "opaque"}}
        metadata = {"index": 0, "extra_content": {"trace": ["second"]}}
        events = [chunk({"role": "assistant", "tool_calls": [call]}),
                  chunk({"tool_calls": [metadata]}), chunk({}, finish_reason="tool_calls")]
    for fields in ({"cost": 0.001, "is_byok": True},
                   {"cost_details": {"upstream_inference_prompt_cost": 0.010}},
                   {"cost_details": {"upstream_inference_completions_cost": 0.003}}):
        events.append({"choices": [], "usage": {"prompt_tokens": 5, "completion_tokens": 2, **fields}})
    return sse(events) + b"data: [DONE]\n\n"


def messages(called, text):
    start = {"type": "message_start", "message": {"id": "msg", "model": "fixture",
             "usage": {"input_tokens": 5, "output_tokens": 1}}}
    if called:
        block = {"type": "text", "text": ""}
        delta = {"type": "text_delta", "text": text}
        stop = "end_turn"
    else:
        block = {"type": "tool_use", "id": "call", "name": "python", "input": {}}
        delta = {"type": "input_json_delta", "partial_json": json.dumps({"code": CODE})}
        stop = "tool_use"
    return sse([start,
                {"type": "content_block_start", "index": 0, "content_block": block},
                {"type": "content_block_delta", "index": 0, "delta": delta},
                {"type": "content_block_stop", "index": 0},
                {"type": "message_delta", "delta": {"stop_reason": stop}, "usage": {"output_tokens": 3}},
                {"type": "message_stop"}])


def gemini(called, text):
    part = {"text": text} if called else {"functionCall": {"id": "call", "name": "python", "args": {"code": CODE}}}
    return sse([{"candidates": [{"content": {"role": "model", "parts": [part]}, "finishReason": "STOP", "index": 0}],
                 "responseId": "resp", "modelVersion": "fixture",
                 "usageMetadata": {"promptTokenCount": 5, "candidatesTokenCount": 2}}])


PROTOCOLS = {"responses": responses, "chat": chat, "messages": messages, "gemini": gemini}


class Server(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        self.send_response(200)
        if self.server.interrupt_catalog and self.path.startswith("/responses/"):
            self.server.interrupt_catalog = False
            self.send_header("Content-Length", "100")
            self.end_headers()
            self.wfile.write(b'{"data":')
            return
        self.end_headers()
        self.wfile.write(json.dumps({"data": [
            {"id": "fixture", "context_window": 100000},
            {"id": "empty", "reasoning": {"supported_efforts": []}},
            {"id": "fixed", "reasoning": {"supported_efforts": ["high"]}},
            {"id": "extended", "reasoning": {"supported_efforts": ["persistent", "max"]}},
        ], "models": [], "has_more": False}).encode())

    def do_POST(self):
        protocol = self.path.split("/")[1]
        body = self.rfile.read(int(self.headers["Content-Length"])).decode()
        called = "tool-ran" in body
        requests.append((protocol, called, json.loads(body)))
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        if protocol == "responses":
            tools = json.loads(body)["tools"]
            tool = next(t for t in tools if t.get("name") == "python")
            self.wfile.write(responses(called, "responses-done", tool["type"] == "custom", {"type": "clock"} in tools))
        else:
            self.wfile.write(PROTOCOLS[protocol](called, f"{protocol}-done"))


def check(binary):
    with tempfile.TemporaryDirectory(prefix="bart-provider-http-") as root:
        root = pathlib.Path(root)
        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Server)
        server.interrupt_catalog = False
        threading.Thread(target=server.serve_forever, daemon=True).start()
        base = f"http://127.0.0.1:{server.server_port}"
        paths = {"responses": "/v1", "chat": "/v1", "messages": "/v1", "gemini": "/v1beta"}
        names = {protocol: f"fixture-{i}" for i, protocol in enumerate(paths)}
        config = root / "config/bart"
        config.mkdir(parents=True)
        (config / "providers.json").write_text(json.dumps(
            {names[protocol]: {"protocol": protocol, "url": f"{base}/{protocol}{path}", "key": False}
             for protocol, path in paths.items()}))
        (config / "settings.json").write_text(json.dumps(
            {"models": {name: {"fixture": {"context_window": 100000}} for name in names.values() if name != names["responses"]}}))
        env = dict(os.environ, XDG_CONFIG_HOME=str(root / "config"), XDG_STATE_HOME=str(root / "state"))
        try:
            for protocol in ("responses", "chat"):
                models = subprocess.check_output([binary, "models", names[protocol]], cwd=root, env=env, text=True)
                offered = [line.split()[0] for line in models.splitlines() if "persistent" in line]
                assert offered == (["extended"] if protocol == "responses" else []), models
            for model in ("fixed", "empty"):
                run = subprocess.run([binary, "--temporary", "--provider", names["responses"], "--model", model,
                                      "--effort", "persistent", "--prompt", "go"],
                                     cwd=root, env=env, capture_output=True, timeout=60)
                assert run.returncode != 0 and b"does not support persistent" in run.stderr, run
                assert not requests, requests
            base_instructions = None
            server.interrupt_catalog = True
            cases = [(protocol, False, False) for protocol in PROTOCOLS]
            cases.extend([("responses", True, False), ("responses", False, True)])
            for protocol, persistent, custom in cases:
                if custom:
                    path = config / "settings.json"
                    settings = json.loads(path.read_text())
                    settings["tool_input"] = {names[protocol]: "custom"}
                    path.write_text(json.dumps(settings))
                requests.clear()
                run = subprocess.run([binary, "--temporary", "--approval", "none", "--provider", names[protocol],
                                      "--model", "fixture", "--prompt", "go",
                                      *(["--effort", "persistent"] if persistent else [])],
                                     cwd=root, env=env, capture_output=True, timeout=60)
                assert run.returncode == 0 and run.stdout.split() == [f"{protocol}-done".encode()], (protocol, run)
                assert [called for _, called, _ in requests] == [False, True], (protocol, requests)
                if protocol == "chat":
                    assert b"cost: ~$0.014000]" in run.stderr, run.stderr
                    call, = [call for message in requests[-1][2]["messages"] for call in message.get("tool_calls", [])]
                    assert call["extra_content"] == {"fixture": {"thought_signature": "opaque"}, "trace": ["second"]}
                elif protocol == "responses":
                    assert b"cost: $0.250000" in run.stderr, run.stderr
                    kind = "custom_tool_call" if custom else "function_call"
                    types = [item["type"] for item in requests[-1][2]["input"]]
                    assert kind in types and f"{kind}_output" in types, types
                    for _, _, body in requests:
                        assert ({"type": "clock"} in body["tools"]) == persistent
                        if persistent:
                            assert body["reasoning"] == {"experimental": {"persistent": {"deadline": "24h"}}}
                            assert body["store"] is False and "reasoning.encrypted_content" in body["include"]
                            assert body["instructions"] == base_instructions
                        else:
                            base_instructions = body["instructions"]
                    if persistent:
                        replay = requests[-1][2]["input"]
                        assert replay[1:-2] == PERSISTENT_ITEMS, replay
                        assert types[-2:] == ["function_call", "function_call_output"], types
                else:
                    assert b"cost:" not in run.stderr, run.stderr
        finally:
            server.shutdown()


check(sys.argv[1])
