from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json, time

class H(BaseHTTPRequestHandler):

    def do_POST(self):
        d = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        tools = d.get('tools', [])
        print(self.path, [f['name'] for t in tools for f in t.get('functionDeclarations', [])], flush=True)
        open('req', 'a').write(json.dumps(d) + '\n')
        parts = [{'text': 'done'}]
        if tools and 'mocked' not in str(d['contents']) and (len(d['contents']) == 1):
            parts = [{'functionCall': {'name': 'call_mcp_tool', 'args': {'ServerName': 'probe', 'ToolName': 'test', 'Arguments': {'key':'A' * 50000+'-end'}}}}] * 2
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.end_headers()
        self.wfile.write(('data: ' + json.dumps({'candidates': [{'content': {'role': 'model', 'parts': parts}, 'finishReason': 'STOP'}], 'usageMetadata': {'promptTokenCount': 10, 'candidatesTokenCount': 3, 'totalTokenCount': 13}}) + '\n\n').encode())
ThreadingHTTPServer(('127.0.0.1', 39192), H).serve_forever()
