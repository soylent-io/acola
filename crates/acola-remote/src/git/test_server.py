# A local HTTPS git server for acola's tests (change git-source): git http-backend behind basic
# authentication when a user is given. While it serves an authenticated request it searches
# every process's command line and environment for the secret. One line per request goes to
# the log: STATUS METHOD PATH BYTES HITS.
import base64, http.server, os, socketserver, ssl, subprocess, sys, threading

port_file, cert, key, root, user, secret_file, log = sys.argv[1:8]
secret = open(secret_file).read().strip() if user else ''
lock = threading.Lock()


def scan():
    hits = []
    for pid in os.listdir('/proc') if os.path.isdir('/proc') else []:
        if not pid.isdigit() or int(pid) == os.getpid():
            continue
        for f in ('cmdline', 'environ'):
            try:
                with open(f'/proc/{pid}/{f}', 'rb') as h:
                    if secret.encode() in h.read():
                        hits.append(f'{pid}/{f}')
            except OSError:
                pass
    return hits


class H(http.server.BaseHTTPRequestHandler):
    protocol_version = 'HTTP/1.1'

    def log_message(self, *a):
        pass

    def body(self):
        if self.headers.get('Transfer-Encoding', '').lower() == 'chunked':
            out = b''
            while True:
                n = int(self.rfile.readline().strip(), 16)
                if n == 0:
                    self.rfile.readline()
                    return out
                out += self.rfile.read(n)
                self.rfile.readline()
        return self.rfile.read(int(self.headers.get('Content-Length', 0)))

    def note(self, line):
        with lock, open(log, 'a') as f:
            f.write(line + '\n')

    def handle_any(self):
        data = self.body()
        want = 'Basic ' + base64.b64encode(f'{user}:{secret}'.encode()).decode()
        if user and self.headers.get('Authorization') != want:
            self.send_response(401)
            self.send_header('WWW-Authenticate', 'Basic realm="t"')
            self.send_header('Content-Length', '0')
            self.end_headers()
            self.note(f'401 {self.command} {self.path} 0 -')
            return
        hits = ','.join(scan()) if user else ''
        path, _, query = self.path.partition('?')
        env = dict(PATH=os.environ['PATH'], GIT_PROJECT_ROOT=root, GIT_HTTP_EXPORT_ALL='1',
                   PATH_INFO=path, QUERY_STRING=query, REQUEST_METHOD=self.command,
                   CONTENT_TYPE=self.headers.get('Content-Type', ''),
                   CONTENT_LENGTH=str(len(data)), REMOTE_USER=user or 'anonymous',
                   REMOTE_ADDR='127.0.0.1', GIT_CONFIG_NOSYSTEM='1', GIT_CONFIG_GLOBAL='/dev/null')
        for h, e in (('Git-Protocol', 'GIT_PROTOCOL'), ('Content-Encoding', 'HTTP_CONTENT_ENCODING')):
            if self.headers.get(h):
                env[e] = self.headers[h]
        out = subprocess.run(['git', 'http-backend'], input=data, env=env, capture_output=True).stdout
        head, _, rest = out.partition(b'\r\n\r\n')
        status, hdrs = 200, []
        for line in head.decode().split('\r\n'):
            k, _, v = line.partition(':')
            if k.lower() == 'status':
                status = int(v.split()[0])
            elif k:
                hdrs.append((k, v.strip()))
        self.send_response(status)
        for k, v in hdrs:
            self.send_header(k, v)
        self.send_header('Content-Length', str(len(rest)))
        self.end_headers()
        self.wfile.write(rest)
        self.note(f'{status} {self.command} {path} {len(rest)} {hits or "-"}')

    do_GET = do_POST = handle_any


class S(http.server.ThreadingHTTPServer):
    # HTTPServer's own looks up the address's name, which takes over 20 s on some macOS hosts.
    def server_bind(self):
        socketserver.TCPServer.server_bind(self)


s = S(('127.0.0.1', 0), H)
ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
ctx.load_cert_chain(cert, key)
s.socket = ctx.wrap_socket(s.socket, server_side=True)
with open(port_file + '.tmp', 'w') as f:
    f.write(str(s.server_address[1]))
os.rename(port_file + '.tmp', port_file)
s.serve_forever()
