#!/usr/bin/env python3
"""D 档 T23 proxy.tcp 场景的 target：HTTP echo，返回可识别的「hello from proxy target」。

proxy.tcp 场景的断言靠「构建容器经 proxy.tcp 访问这里、拿到这段正文」来证明双向隧道走通。
对任意 GET/HEAD 请求返回 200 + 固定正文。绑定 0.0.0.0:8080。
"""
from http.server import BaseHTTPRequestHandler, HTTPServer


class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        self._respond()

    def do_HEAD(self):
        self._respond()

    def _respond(self):
        body = b"hello from proxy target"
        self.send_response(200)
        self.send_header("Content-Type", "text/plain")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args):
        pass  # 静默，避免构建日志刷屏


if __name__ == "__main__":
    HTTPServer(("0.0.0.0", 8080), Handler).serve_forever()
