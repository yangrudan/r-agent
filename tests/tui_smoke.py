"""Run after cargo build: python3 tests/tui_smoke.py (Unix PTY, no third-party packages)."""
import fcntl
import http.server
import json
import os
import pty
import select
import struct
import subprocess
import termios
import threading
import time
import tempfile

requests = []
completed = []
try:
    import pyte
    screen = pyte.Screen(100, 30)
    screen_stream = pyte.ByteStream(screen)
except ImportError:
    screen = None


class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        assert self.path == '/v1/models'
        assert self.headers['Authorization'] == 'Bearer test-key'
        self.send_response(200)
        self.send_header('Content-Type', 'application/json')
        self.end_headers()
        self.wfile.write(json.dumps({'data': [{'id': 'First'}, {'id': 'Second'}]}).encode())

    def do_POST(self):
        assert self.path == '/v1/chat/completions'
        body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        assert body['messages'][0]['role'] == 'system'
        body['messages'] = body['messages'][1:]
        requests.append(body)
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.end_headers()
        answer = '\n'.join(f'LINE-{i:03d}' for i in range(100)) if body['messages'][-1]['content'] == 'scroll-test' else '你好'
        for field, content in [('reasoning_content', '思考中'), ('content', answer)]:
            wire = ('data: ' + json.dumps({'choices': [{'delta': {field: content}}]}, ensure_ascii=False) + '\r\n\r\n').encode()
            for byte in wire:
                self.wfile.write(bytes([byte]))
                self.wfile.flush()
            time.sleep(0.15)
        self.wfile.write(b'data: [DONE]\n\n')
        self.wfile.flush()
        completed.append(body)


server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Handler)
threading.Thread(target=server.serve_forever, daemon=True).start()
master, slave = pty.openpty()
fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', 30, 100, 0, 0))
before = termios.tcgetattr(slave)
env = dict(os.environ, MASS_API_KEY='test-key', TERM='xterm-256color')
process = subprocess.Popen(['target/debug/R', '--base-url', f'http://127.0.0.1:{server.server_port}/v1', '--model', 'First'], stdin=slave, stdout=slave, stderr=slave, env=env)
output = bytearray()


def pump(seconds=0.3):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        ready, _, _ = select.select([master], [], [], 0.02)
        if ready:
            data = os.read(master, 65536)
            output.extend(data)
            if screen is not None:
                screen_stream.feed(data)


def send(text):
    os.write(master, text.encode())
    pump()


def wait_for(predicate, timeout=3):
    deadline = time.monotonic() + timeout
    while not predicate() and time.monotonic() < deadline:
        pump(0.1)
    return predicate()


try:
    pump(0.5)
    send('/')
    assert wait_for(lambda: b'/steer' in output and b'/usage' in output), 'slash command popup was not displayed'
    send('\x15')  # Ctrl+U resets input and closes the popup
    send('/model\r')
    assert b'Second' in output, 'live /models results were not displayed'
    send('\x1b[B')  # Down
    send('\r')
    send('hello\r')
    assert wait_for(lambda: len(completed) >= 1), 'first response did not finish'
    pump(0.3)
    assert requests[0]['model'] == 'Second', requests
    assert requests[0]['stream'] is True
    assert requests[0]['messages'] == [{'role': 'user', 'content': 'hello'}]
    send('followup\r')
    assert wait_for(lambda: len(completed) >= 2), 'response 2 did not finish'
    pump(0.2)
    assert requests[1]['messages'] == [
        {'role': 'user', 'content': 'hello'},
        {'role': 'assistant', 'content': '你好'},
        {'role': 'user', 'content': 'followup'},
    ], requests
    send('draft')
    send('\x1b[A')  # Recall latest submitted prompt.
    send('\r')
    assert wait_for(lambda: len(completed) >= 3), 'response 3 did not finish'
    pump(0.2)
    assert requests[2]['messages'][-1]['content'] == 'followup'
    send('draft')
    send('\x1b[A')
    send('\x1b[B')  # Return to the original draft.
    send('\r')
    assert wait_for(lambda: len(completed) >= 4), 'response 4 did not finish'
    pump(0.2)
    assert requests[3]['messages'][-1]['content'] == 'draft'
    send('/clear\r')
    send('fresh\r')
    assert wait_for(lambda: len(completed) >= 5), 'response 5 did not finish'
    pump(0.2)
    assert requests[4]['messages'] == [{'role': 'user', 'content': 'fresh'}]
    with tempfile.TemporaryDirectory(prefix='r-agent-files-') as directory:
        path = os.path.join(directory, 'sample.py')
        with open(path, 'w') as file:
            file.write('print(12345)')
        send('/read ' + path + '\r')
        assert wait_for(lambda: len(completed) >= 6), 'response 6 did not finish'
        pump(0.2)
        attached = requests[-1]['messages'][-1]['content']
        assert 'print(12345)' in attached and path in attached
        os.remove(path)
        send('解释刚才的代码\r')
        assert wait_for(lambda: len(completed) >= 7), 'response 7 did not finish'
        pump(0.2)
        assert requests[-1]['messages'][-3]['content'] == attached, 'file content must survive in context'
        before_failed = len(requests)
        send('/read /not-found-r-agent.py\r')
        pump(0.5)
        assert len(requests) == before_failed, 'file read failure must not send a request'
    send('old')
    send('\x01\x0b')  # Ctrl+A, Ctrl+K clear the line.
    send('keepDROP')
    send('\x1b[D' * 4 + '\x0b')  # Move left, kill suffix.
    send('\x01new-')
    send('\x05!\r')  # Ctrl+E, append, submit.
    assert wait_for(lambda: len(completed) >= 8), 'response 8 did not finish'
    pump(0.2)
    assert requests[-1]['messages'][-1]['content'] == 'new-keep!'
    send('/clear\r')
    send('scroll-test\r')
    assert wait_for(lambda: len(completed) >= 9), 'response 9 did not finish'
    pump(0.2)
    output.clear()
    send('\x1b[<64;5;5M' * 40)  # SGR wheel up over chat.
    if screen is not None:
        assert wait_for(lambda: any('LINE-000' in row for row in screen.display)), screen.display
    output.clear()
    send('\x1b[F')  # End restores follow-to-bottom.
    if screen is not None:
        assert wait_for(lambda: any('LINE-099' in row for row in screen.display)), screen.display
    output.clear()
    send('\x1b[1;2A' * 40)  # Shift+Up scrolls chat, not input history.
    if screen is not None:
        assert wait_for(lambda: any('LINE-000' in row for row in screen.display)), screen.display
    send('\x03')
    assert process.poll() is None, 'first Ctrl+C must not exit'
    send('x')  # Any other key cancels confirmation.
    send('\x03')
    assert process.poll() is None, 'typing must reset exit confirmation'
    send('\x03')
    process.wait(timeout=5)
    assert process.returncode == 0, output.decode(errors='replace')
    assert termios.tcgetattr(slave) == before, 'terminal modes were not restored'
    print('PASS: live model picker, model switch, streaming chat, history, local file attachment, missing-file error, /clear, mouse and keyboard scrolling, Ctrl+C confirmation, terminal restoration')
finally:
    if process.poll() is None:
        process.kill()
        process.wait()
    os.close(master)
    os.close(slave)
    server.shutdown()
