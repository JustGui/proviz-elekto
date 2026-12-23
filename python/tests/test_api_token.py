import json
import os
import threading
import unittest
from http.server import BaseHTTPRequestHandler, HTTPServer
from unittest.mock import patch

from proviz_elekto.client import ProvizElekto


class ApiTokenTests(unittest.TestCase):
    def setUp(self):
        self.seen = seen = []

        class Handler(BaseHTTPRequestHandler):
            def do_GET(self):
                seen.append(self.headers.get("Authorization"))
                body = json.dumps({"rates": {}}).encode()
                self.send_response(200)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *args):
                pass

        self.server = HTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.addCleanup(self.server.server_close)
        self.addCleanup(self.server.shutdown)

    def sent(self, env, **kwargs):
        env = {"PROVIZ_HOST": "127.0.0.1", "PROVIZ_PORT": str(self.server.server_port), **env}
        with patch.dict(os.environ, env):
            if "PROVIZ_API_TOKEN" not in env:
                os.environ.pop("PROVIZ_API_TOKEN", None)
            ProvizElekto(**kwargs)._get("/fx/rates")
        return self.seen[-1]

    def test_token_from_the_environment_or_the_argument(self):
        self.assertEqual(self.sent({"PROVIZ_API_TOKEN": " env-token "}), "Bearer env-token")
        self.assertEqual(self.sent({}, api_token="arg-token"), "Bearer arg-token")

    def test_no_header_without_a_token(self):
        self.assertIsNone(self.sent({}))
        self.assertIsNone(self.sent({"PROVIZ_API_TOKEN": ""}))
