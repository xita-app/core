"""재시작 회귀 매트릭스용 가짜 모델 (OpenAI chat completions, SSE).

  mock_llm.py <port> <mode> <delay초>

mode
  slow  delay 초 뒤 고정 답을 준다 (데몬 재시작이 턴 도중에 끼게).
  ask   도구 결과가 없으면 곧바로 ask_user 질문을 보내고, 도구 결과가 있으면 delay 초 뒤 답한다.
  quota 늘 429 insufficient_quota (쿼터 소진) — 폴백 카드 경로용.
  tool  도구 결과가 없으면 셸로 delay 초 sleep 을 부르고, 도구 결과가 있으면 곧바로 답한다 (도구가 도는 도중의 재시작).

실제 provider 처럼, assistant 의 tool_call 에 짝이 되는 tool 메시지가 없으면 400 으로 거절한다
(워커가 강제로 죽어 로그에 짝 없는 호출이 남았을 때 다음 턴이 깨지는지 잡는다).
그림(image_url)이 든 요청이면 답 끝에 " 그림받음" 을 붙인다.
"""
import json
import sys
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PORT = int(sys.argv[1])
MODE = sys.argv[2]
DELAY = float(sys.argv[3])
ANSWER = "매트릭스_최종답"


def unpaired(messages):
    """tool 결과가 없는 assistant tool_call id 들"""
    called = []
    answered = set()
    for m in messages:
        for c in m.get("tool_calls") or []:
            called.append(c.get("id"))
        if m.get("role") == "tool":
            answered.add(m.get("tool_call_id"))
    return [c for c in called if c not in answered]


def has_image(messages):
    for m in messages:
        content = m.get("content")
        if isinstance(content, list) and any(p.get("type") == "image_url" for p in content):
            return True
    return False


class H(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def send(self, code, ctype, body):
        self.send_response(code)
        self.send_header("content-type", ctype)
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        self.send(200, "application/json", json.dumps({"data": [{"id": "m"}]}).encode())

    def do_POST(self):
        n = int(self.headers.get("content-length", "0"))
        req = json.loads(self.rfile.read(n) or b"{}")
        messages = req.get("messages", [])
        bad = unpaired(messages)
        if bad:
            err = {"error": {"message": f"tool_call without result: {bad}", "type": "invalid_request_error"}}
            self.send(400, "application/json", json.dumps(err).encode())
            return
        if MODE == "quota":
            # 월간 쿼터 소진 (실제 token-plan 응답 모양) — 폴백 카드가 뜨는 경로를 재현한다
            err = {"error": {"message": "Your token-plan 1-month quota has been exhausted.", "type": "insufficient_quota", "code": "insufficient_quota"}}
            self.send(429, "application/json", json.dumps(err).encode())
            return
        got_tool = any(m.get("role") == "tool" for m in messages)
        if MODE == "tool" and not got_tool:
            # 도구를 delay 초 동안 돌린다 (셸 sleep) — 도구가 도는 도중의 재시작을 재현한다
            args = json.dumps({"command": f"sleep {int(DELAY)}; echo 도구끝", "timeout_secs": int(DELAY) + 60})
            call = {"index": 0, "id": "t1", "type": "function", "function": {"name": "shell", "arguments": args}}
            chunks = [
                {"choices": [{"index": 0, "delta": {"role": "assistant", "content": "도구를 돌린다", "tool_calls": [call]}}]},
                {"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]},
            ]
            out = "".join(f"data: {json.dumps(c)}\n\n" for c in chunks) + "data: [DONE]\n\n"
            self.send(200, "text/event-stream", out.encode())
            return
        if MODE == "tool":
            text = ANSWER
            chunks = [
                {"choices": [{"index": 0, "delta": {"role": "assistant", "content": text}}]},
                {"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]},
            ]
            out = "".join(f"data: {json.dumps(c)}\n\n" for c in chunks) + "data: [DONE]\n\n"
            self.send(200, "text/event-stream", out.encode())
            return
        if MODE == "ask" and not got_tool:
            args = json.dumps({"questions": [{"question": "어느 쪽?", "options": [{"label": "A"}, {"label": "B"}]}]})
            call = {"index": 0, "id": "q1", "type": "function", "function": {"name": "ask_user", "arguments": args}}
            chunks = [
                {"choices": [{"index": 0, "delta": {"role": "assistant", "tool_calls": [call]}}]},
                {"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]},
            ]
        else:
            time.sleep(DELAY)
            text = ANSWER + (" 그림받음" if has_image(messages) else "")
            chunks = [
                {"choices": [{"index": 0, "delta": {"role": "assistant", "content": text}}]},
                {"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]},
            ]
        out = "".join(f"data: {json.dumps(c)}\n\n" for c in chunks) + "data: [DONE]\n\n"
        self.send(200, "text/event-stream", out.encode())


ThreadingHTTPServer(("127.0.0.1", PORT), H).serve_forever()
