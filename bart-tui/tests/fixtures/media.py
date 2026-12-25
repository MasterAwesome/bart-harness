import base64
import http.server
import io
import json
import os
import pathlib
import subprocess
import sys
import tempfile
import threading
import urllib.parse
import wave

png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP4/x8AAwAB/2+Bq7YAAAAASUVORK5CYII="
pcm = bytes(64)
buffer = io.BytesIO()
with wave.open(buffer, "wb") as audio:
    audio.setparams((1, 2, 24000, 0, "NONE", ""))
    audio.writeframes(pcm)
wav = buffer.getvalue()
video = b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00isommp42"
video += (20).to_bytes(4, "big") + b"hdlr" + bytes(8) + b"vide"
modalities = ["text", "audio", "image", "video", "file"]
image = base64.b64decode(png)


def encode(data):
    return base64.b64encode(data).decode()


def chunk(delta, finish=None):
    return {"choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}


class Endpoint(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def send(self, data, mime):
        self.send_response(200)
        self.send_header("Content-Type", mime)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def respond(self, value):
        self.send(json.dumps(value).encode(), "application/json")

    def stream(self, *events):
        data = [b"\xef\xbb\xbf: open\r\n"]
        for event in events:
            payload = b"[DONE]" if event == "[DONE]" else json.dumps(event).encode()
            data.append(b"data: " + payload.replace(b"{", b"{\r\ndata:", 1) + b"\r\n\r\n")
        self.send(b"".join(data), "text/event-stream")

    def do_GET(self):
        if self.path == "/generator/videos/job/content":
            self.send(video, "video/mp4")
            return
        query = urllib.parse.parse_qs(urllib.parse.urlsplit(self.path).query)
        if self.server.strict and query:
            self.send_error(422)
            return
        outputs = query.get("output_modalities", ["text"])[0].split(",")
        if query and "output_modalities" in query:
            assert set(modalities[:-1] + ["speech"]) <= set(outputs)
        model = {"id": "fixture", "context_window": 100000, "input_modalities": modalities,
                 "output_modalities": modalities if not self.server.code else ["text"], **self.server.model}
        if self.path.startswith("/generator/"):
            model.update(output_modalities=self.server.outputs, supported_parameters=["temperature"])
        self.respond({"data": [model], "models": [
            {"name": "models/fixture", "inputTokenLimit": 100000, "supportedGenerationMethods": ["generateContent"],
             "inputModalities": modalities, "outputModalities": modalities}]})

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if self.path.startswith("/generator/"):
            self.server.generated.append(body)
            self.generate(body)
            return
        self.server.turns.append(body)
        if self.path.endswith("/responses"):
            item = {"type": "image_generation_call", "id": "ig", "result": png, "status": "completed"}
            response = {"id": "r", "created_at": 1, "model": "fixture", "object": "response",
                        "status": "completed", "output": [item], "error": None, "incomplete_details": None}
            start = {"type": "response.output_item.added", "sequence_number": 0, "output_index": 0,
                     "item": {"type": item["type"], "id": "ig", "status": "in_progress"}}
            if self.server.interrupt:
                self.stream(start)
                return
            self.stream(start,
                        {"type": "response.image_generation_call.partial_image", "partial_image_b64": png},
                        {"type": "response.output_item.done", "sequence_number": 2, "output_index": 0, "item": item},
                        {"type": "response.completed", "sequence_number": 3, "response": response})
        elif ":streamGenerateContent" in self.path:
            parts = [{"text": "before"}, {"inlineData": {"mimeType": "image/png", "data": png},
                                           "thoughtSignature": "signature"}, {"text": "after"}]
            self.stream({"candidates": [{"content": {"role": "model", "parts": parts}, "finishReason": "STOP"}]})
        elif self.server.invalid:
            calls = [{"index": i, "id": "duplicate", "type": "function",
                      "function": {"name": "python", "arguments": "{}"}} for i in range(2)]
            self.stream(chunk({"images": [{"image_url": {"url": "data:image/png;base64," + png}}]}),
                        chunk({"tool_calls": calls}, "tool_calls"), "[DONE]")
        elif self.server.code and len(self.server.turns) == 1:
            call = {"index": 0, "id": "call", "type": "function",
                    "function": {"name": "python", "arguments": json.dumps({"code": self.server.code})}}
            self.stream(chunk({"tool_calls": [call]}, "tool_calls"), "[DONE]")
        elif body.get("modalities") and len(self.server.turns) == 1:
            self.stream(chunk({"content": "before"}),
                        chunk({"images": [{"image_url": {"url": "data:image/png;base64," + encode(self.server.image)}}]}),
                        chunk({"content": "after"}, "stop"), "[DONE]")
        else:
            self.stream(chunk({"content": "finished"}, "stop"), "[DONE]")

    def generate(self, body):
        if self.path.endswith("/chat/completions") and "audio" in body["modalities"]:
            if body["stream"]:
                self.stream(*(chunk({"audio": {"data": encode(data)}}) for data in (pcm[:16], pcm[16:])), "[DONE]")
            else:
                self.respond({"choices": [{"message": {"audio": {"data": encode(wav)}}}]})
        elif self.path.endswith("/chat/completions"):
            message = {"content": "done", "images": [{"image_url": {"url": "data:image/png;base64," + png}}]}
            self.respond({"choices": [{"message": message}]})
        elif self.path.endswith("/responses"):
            self.respond({"output": [{"type": "image_generation_call", "result": png}]})
        elif self.path in ("/generator/images/generations", "/generator/images"):
            self.respond({"data": [{"b64_json": png}]})
        elif self.path.endswith("/audio/speech"):
            self.send(wav, "audio/wav")
        elif self.path.endswith("/videos"):
            self.respond({"id": "job", "status": "completed"})
        elif self.path.endswith(":generateContent"):
            data = ({"mimeType": self.server.audio_type, "data": encode(pcm)}
                    if "AUDIO" in body["generationConfig"]["responseModalities"] else {"mimeType": "image/png", "data": png})
            self.respond({"candidates": [{"content": {"parts": [{"inlineData": data}]}}]})
        elif self.path.endswith("/interactions"):
            self.respond({"steps": [{"type": "model_output", "content": [{"type": "video", "data": encode(video)}]}]})
        else:
            self.send_error(404)


def run(server, protocol, target=None, code=None, prompts=1, flags=()):
    server.generated, server.turns, server.code = [], [], code
    with tempfile.TemporaryDirectory() as tmp:
        root = pathlib.Path(tmp)
        work = root / "workspace"
        work.mkdir()
        (work / "input.png").write_bytes(image)
        (work / "sound.wav").write_bytes(wav)
        (work / "clip.mp4").write_bytes(video)
        (work / "notes.pdf").write_bytes(b"%PDF-1.4\n%%EOF\n")
        config = root / "config/bart"
        config.mkdir(parents=True)
        base = f"http://127.0.0.1:{server.server_port}"
        providers = {"local": {"protocol": protocol, "url": base + "/agent", "key": False}}
        if target:
            kind, backend, method = target
            if backend:
                providers["other"] = {"protocol": backend, "url": base + "/generator", "key": False}
            route = {"provider": "other" if backend else "local", "model": "fixture", "method": method}
            if kind == "audio":
                route["voice"] = "fixture-voice"
            (config / "settings.json").write_text(json.dumps({"generation": {kind: route}}))
        (config / "providers.json").write_text(json.dumps(providers))
        env = dict(os.environ, XDG_CONFIG_HOME=str(root / "config"), XDG_STATE_HOME=str(root / "state"))
        command = [sys.argv[1], "--provider", "local", "--model", "fixture", "--json", *flags]
        files = []
        with subprocess.Popen(command, env=env, cwd=work, text=True, stdin=subprocess.PIPE,
                              stdout=subprocess.PIPE) as child:
            timer = threading.Timer(20, child.kill)
            timer.start()
            try:
                for i in range(prompts):
                    print(json.dumps({"type": "user", "text": f"private message {i}"}), file=child.stdin, flush=True)
                    events = []
                    for line in child.stdout:
                        event = json.loads(line)
                        events.append(event)
                        if event["type"] == "media":
                            data = pathlib.Path(event["path"]).read_bytes()
                            assert event["bytes"] == len(data)
                            files.append((event["mime"], event["call_id"], data))
                        if event["type"] in ("turn_done", "request_rejected"):
                            break
                    if server.interrupt or server.invalid:
                        assert events[-1].get("status") == "failed" and not files, events
                        assert not list((root / "state").rglob("media-*"))
                    else:
                        assert events and events[-1].get("status") == "completed", events
                    assert png not in json.dumps(events)
                child.stdin.close()
                assert child.wait() == 0
            finally:
                timer.cancel()
                if child.poll() is None:
                    child.kill()
        return files


def assert_no_generation(server, target=None, flags=()):
    assert not run(server, "chat", target, flags=flags)
    assert "image_gen(" not in json.dumps(server.turns[0]["tools"]) and not server.generated
    assert "modalities" not in server.turns[0]


with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Endpoint) as server:
    server.strict = server.interrupt = server.invalid = False
    server.model = {}
    server.outputs = modalities
    server.image = image
    server.audio_type = "audio/L16;rate=24000"
    threading.Thread(target=server.serve_forever, daemon=True).start()
    if sys.argv[2:] == ["--jail"]:
        server.strict = True
        for target in [("image", "gemini", "content"), ("image", None, "chat")]:
            assert_no_generation(server, target, ("--jail", "--no-network"))
        server.shutdown()
        sys.exit(0)
    for backend, method, kind, mime, expected in [
        ("chat", "chat", "image", "image/png", image),
        ("responses", "hosted", "image", "image/png", image),
        ("responses", "images", "image", "image/png", image),
        ("chat", "image_generations", "image", "image/png", image),
        ("gemini", "content", "image", "image/png", image),
        ("chat", "chat", "audio", "audio/wav", wav),
        ("responses", "streaming_audio", "audio", "audio/wav", wav),
        ("chat", "speech", "audio", "audio/wav", wav),
        ("gemini", "content", "audio", "audio/wav", wav),
        ("chat", "videos", "video", "video/mp4", video),
        ("gemini", "interactions", "video", "video/mp4", video),
    ]:
        sources = {
            ("chat", "image"): ["sound.wav", "clip.mp4"],
            ("content", "image"): ["input.png"],
            ("hosted", "image"): ["notes.pdf", "sound.wav"],
            ("images", "image"): ["input.png"],
            ("videos", "video"): ["input.png"],
            ("interactions", "video"): ["input.png"],
        }.get((method, kind))
        references = f", references={sources!r}" if sources else ""
        code = f"file, = {kind}_gen('brief'{references})\nprint(file.stat().st_size)"
        files = run(server, "chat", (kind, backend, method), code)
        assert files == [(mime, "call", expected)], (method, [item[:2] for item in files],
                                                   server.turns[-1]["messages"][-1])
        first, last = server.turns
        assert f"{kind}_gen(" in json.dumps(first["tools"]) and "modalities" not in first
        assert "bart.media[1]" in last["messages"][-1]["content"] and png not in json.dumps(last)
        request, = server.generated
        assert "private message" not in json.dumps(request) and "python" not in json.dumps(request)
        if kind == "audio":
            if method == "content":
                voice = request["generationConfig"]["speechConfig"]["voiceConfig"]["prebuiltVoiceConfig"]["voiceName"]
            else:
                voice = request.get("audio", request)["voice"]
            assert voice == "fixture-voice"
        if method == "content" and kind == "image":
            assert request["contents"][0]["parts"][0]["inlineData"]["data"] == png
        if method in ("images", "videos"):
            assert request["input_references"][0]["image_url"]["url"] == "data:image/png;base64," + png
        if method == "interactions":
            assert request["input"][0] == {"type": "image", "mime_type": "image/png", "data": png}
        if method == "chat" and kind == "image":
            assert request["modalities"] == ["text", "image"]
            parts = request["messages"][0]["content"]
            assert parts[0]["input_audio"] == {"format": "wav", "data": encode(wav)}
            assert parts[1]["video_url"]["url"] == "data:video/mp4;base64," + encode(video)
        if method == "hosted":
            parts = request["input"][0]["content"]
            assert parts[0]["type"] == "input_file"
            assert parts[1]["audio_url"] == "data:audio/wav;base64," + encode(wav)
            assert request["tools"] == [{"type": "image_generation"}] and request["store"] is False
        else:
            assert "tools" not in request

    server.audio_type = "audio/pcm16;rate=16000"
    (mime, call_id, recording), = run(server, "chat", ("audio", "gemini", "content"), "audio_gen('brief')")
    assert (mime, call_id) == ("audio/wav", "call")
    with wave.open(io.BytesIO(recording)) as audio:
        assert audio.getframerate() == 16000 and audio.readframes(32) == pcm

    for protocol, method in [("responses", "hosted"), ("gemini", "content"), ("chat", "chat")]:
        server.image = image + bytes(1 << 20) if protocol == "chat" else image
        files = run(server, protocol, ("image", None, method), prompts=2)
        assert not server.generated and files == [("image/png", None, server.image)] * (1 if protocol == "chat" else 2)
        first, followup = server.turns
        assert "image_gen(" not in json.dumps(first["tools"])
        if protocol == "responses":
            assert {"type": "image_generation"} in first["tools"] and first["tool_choice"] == "auto"
        if protocol == "gemini":
            assert first["generationConfig"]["responseModalities"] == ["TEXT", "IMAGE"]
            parts = next(row["parts"] for row in followup["contents"] if row["role"] == "model")
            assert parts[1]["thoughtSignature"] == "signature" and parts[1]["inlineData"]["data"] == png
        else:
            assert "bart.media[1]" in json.dumps(followup) and png not in json.dumps(followup)

    server.image = image
    for params, tools in [([], True), ([None], True), (["tools"], True), (["temperature"], False)]:
        server.model = {"supported_parameters": params}
        assert run(server, "chat", ("image", None, "chat")) == [("image/png", None, image)]
        assert ("tools" in server.turns[0]) == tools, params
    server.model["output_modalities"] = ["image"]
    run(server, "chat", ("image", None, "chat"))
    assert server.turns[0]["modalities"] == ["image"]
    server.invalid = True
    run(server, "chat", ("image", "chat", "chat"))
    assert "tools" not in server.turns[0] and not server.generated
    server.invalid = False
    server.model = {"output_modalities": ["text"], "supported_parameters": ["tools"]}
    server.outputs = ["image"]
    run(server, "chat", ("image", "chat", "chat"), "image_gen('brief')")
    assert server.generated[0]["modalities"] == ["image"]
    server.model = {}
    server.strict = True
    assert_no_generation(server)
    server.interrupt = True
    run(server, "responses", ("image", None, "hosted"))
    assert len(server.turns) == 1
    server.interrupt, server.invalid = False, True
    run(server, "chat", ("image", None, "chat"))
    assert len(server.turns) == 1
    server.shutdown()
