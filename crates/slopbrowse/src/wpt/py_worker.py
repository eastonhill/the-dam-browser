#!/usr/bin/env python3
"""Persistent wptserve-compatible Python handler worker for SlopBrowse's WPT server.

Protocol: newline-delimited JSON on stdin/stdout (bodies base64-encoded).
"""

import base64
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timedelta, timezone
from http.cookies import BaseCookie, Morsel
import importlib.util
import io
import json
import os
import sys
import threading
import traceback
import types
from urllib.parse import parse_qsl, urlsplit
import uuid

# Reserve the real stdout strictly for JSON-lines protocol replies so stray
# print() calls in WPT handlers never corrupt the stream.
PROTO_OUT = sys.stdout
sys.stdout = sys.stderr

_MISSING = object()
_OUT_LOCK = threading.Lock()
_IMPORT_LOCK = threading.RLock()


def _iso_encode(val):
    if isinstance(val, bytes):
        return val
    if isinstance(val, str):
        return val.encode("iso-8859-1", errors="replace")
    return str(val).encode("iso-8859-1", errors="replace")


def _iso_decode(val):
    if isinstance(val, str):
        return val
    if isinstance(val, bytes):
        return val.decode("iso-8859-1")
    return str(val)


def _setup_sys_path(doc_root):
    if not doc_root:
        return
    doc_root = os.path.abspath(doc_root)
    candidates = [
        doc_root,
        os.path.join(doc_root, "tools", "wptserve"),
        os.path.join(doc_root, "tools"),
    ]
    with _IMPORT_LOCK:
        for p in candidates:
            if os.path.isdir(p) and p not in sys.path:
                sys.path.append(p)


def _ensure_wptserve_shims():
    """Install lightweight wptserve shims only if real wptserve is not importable."""
    with _IMPORT_LOCK:
        try:
            import wptserve  # noqa: F401
            return
        except ImportError:
            pass

        pkg = types.ModuleType("wptserve")
        pkg.__path__ = []

        utils_mod = types.ModuleType("wptserve.utils")

        class HTTPException(Exception):
            def __init__(self, code, message=""):
                super().__init__(message)
                self.code = code
                self.message = message

        utils_mod.isomorphic_encode = _iso_encode
        utils_mod.isomorphic_decode = _iso_decode
        utils_mod.HTTPException = HTTPException

        stash_mod = types.ModuleType("wptserve.stash")

        class StashError(Exception):
            pass

        stash_mod.StashError = StashError

        handlers_mod = types.ModuleType("wptserve.handlers")

        def json_handler(func):
            def inner(request, response):
                rv = func(request, response)
                if isinstance(rv, tuple):
                    if len(rv) == 3:
                        status, headers, data = rv
                        return status, headers, json.dumps(data)
                    if len(rv) == 2:
                        headers, data = rv
                        return headers, json.dumps(data)
                response.headers.set(b"Content-Type", b"application/json")
                return json.dumps(rv)
            return inner

        handlers_mod.json_handler = json_handler
        handlers_mod.HTTPException = HTTPException

        pkg.utils = utils_mod
        pkg.stash = stash_mod
        pkg.handlers = handlers_mod
        sys.modules["wptserve"] = pkg
        sys.modules["wptserve.utils"] = utils_mod
        sys.modules["wptserve.stash"] = stash_mod
        sys.modules["wptserve.handlers"] = handlers_mod


# Shared in-memory stash across all requests handled by this worker process.
_STASH_DATA = {}
_STASH_LOCK = threading.RLock()


class StashError(Exception):
    pass


def _stash_error_cls():
    mod = sys.modules.get("wptserve.stash")
    if mod is not None and hasattr(mod, "StashError"):
        return mod.StashError
    return StashError


class Stash:
    """wptserve-compatible in-memory write-once / read-once Stash."""

    lock = _STASH_LOCK

    def __init__(self, default_path):
        self.default_path = default_path
        self.data = _STASH_DATA
        self.lock = _STASH_LOCK

    def _wrap_key(self, key, path):
        if path is None:
            path = self.default_path
        path_b = _iso_encode(path)
        if isinstance(key, bytes):
            key_s = key.decode("ascii", errors="replace")
        else:
            key_s = str(key)
        try:
            key_norm = uuid.UUID(key_s).bytes
        except ValueError:
            key_norm = _iso_encode(key)
        return (path_b, key_norm)

    def put(self, key, value, path=None):
        if value is None:
            raise ValueError("SharedStash value may not be set to None")
        internal_key = self._wrap_key(key, path)
        with self.lock:
            if internal_key in self.data:
                raise _stash_error_cls()(
                    f"Tried to overwrite existing shared stash value for key {internal_key}"
                )
            self.data[internal_key] = value

    def take(self, key, path=None):
        internal_key = self._wrap_key(key, path)
        with self.lock:
            return self.data.pop(internal_key, None)


class MultiDict(dict):
    """wptserve-compatible MultiDict with bytes keys/values (tolerant of str keys)."""

    def _norm_key(self, key):
        return _iso_encode(key)

    def __contains__(self, key):
        return dict.__contains__(self, self._norm_key(key))

    def __setitem__(self, name, value):
        dict.__setitem__(self, self._norm_key(name), [value])

    def add(self, name, value):
        k = self._norm_key(name)
        if dict.__contains__(self, k):
            dict.__getitem__(self, k).append(value)
        else:
            dict.__setitem__(self, k, [value])

    def __getitem__(self, key):
        return self.first(key)

    def first(self, key, default=_MISSING):
        k = self._norm_key(key)
        if dict.__contains__(self, k):
            vals = dict.__getitem__(self, k)
            if vals:
                return vals[0]
        if default is not _MISSING:
            return default
        raise KeyError(key)

    def last(self, key, default=_MISSING):
        k = self._norm_key(key)
        if dict.__contains__(self, k):
            vals = dict.__getitem__(self, k)
            if vals:
                return vals[-1]
        if default is not _MISSING:
            return default
        raise KeyError(key)

    def get(self, key, default=None):
        return self.first(key, default)

    def get_list(self, key):
        k = self._norm_key(key)
        if dict.__contains__(self, k):
            return list(dict.__getitem__(self, k))
        return []


class RequestHeaders(dict):
    """Case-insensitive request headers mapping bytes keys to bytes values."""

    def __init__(self, pairs):
        super().__init__()
        self._lists = {}
        for k, v in pairs:
            kb = _iso_encode(k).lower()
            vb = _iso_encode(v)
            self._lists.setdefault(kb, []).append(vb)
        for kb, vals in self._lists.items():
            sep = b"; " if kb == b"cookie" else b", "
            dict.__setitem__(self, kb, sep.join(vals))

    def _norm(self, key):
        return _iso_encode(key).lower()

    def __contains__(self, key):
        return dict.__contains__(self, self._norm(key))

    def __getitem__(self, key):
        return dict.__getitem__(self, self._norm(key))

    def get(self, key, default=None):
        return dict.get(self, self._norm(key), default)

    def get_list(self, key, default=_MISSING):
        k = self._norm(key)
        if k in self._lists:
            return list(self._lists[k])
        if default is not _MISSING:
            return default
        return []

    def get_first(self, key, default=_MISSING):
        k = self._norm(key)
        if k in self._lists and self._lists[k]:
            return self._lists[k][0]
        if default is not _MISSING:
            return default
        raise KeyError(key)


class CookieValue:
    def __init__(self, morsel):
        self.key = _iso_encode(morsel.key)
        self.value = _iso_encode(morsel.value)
        for attr in ("expires", "path", "comment", "domain", "max-age", "secure", "version", "httponly"):
            setattr(self, attr.replace("-", "_"), morsel[attr])
        self._str = morsel.OutputString()

    def __str__(self):
        return self._str

    def __repr__(self):
        return self._str

    def __eq__(self, other):
        if hasattr(other, "value"):
            return self.value == other.value
        if isinstance(other, str):
            return self.value == _iso_encode(other)
        return self.value == other


class Cookies(MultiDict):
    def __getitem__(self, key):
        return self.last(key)


class Authentication:
    def __init__(self, headers):
        self.username = None
        self.password = None
        if b"authorization" in headers:
            raw = headers.get(b"authorization", b"")
            parts = raw.split(b" ", 1)
            if len(parts) == 2 and parts[0].lower() == b"basic":
                try:
                    decoded = base64.b64decode(parts[1])
                    if b":" in decoded:
                        self.username, self.password = decoded.split(b":", 1)
                except Exception:
                    pass


class ServerConfig(dict):
    """wptserve-compatible config supporting both dict and attribute access."""

    def __getattr__(self, key):
        try:
            return self[key]
        except KeyError as exc:
            raise AttributeError(key) from exc

    def as_dict(self):
        return dict(self)


class ServerEnv:
    def __init__(self, request, config):
        self._request = request
        self.config = ServerConfig(config)
        self._stash = None

    @property
    def stash(self):
        if self._stash is None:
            self._stash = Stash(self._request.url_parts.path)
        return self._stash


class Request:
    def __init__(self, req_data):
        self.doc_root = req_data.get("doc_root", "")
        self.route_match = {}
        self.client_address = ("127.0.0.1", 0)
        self.protocol_version = "HTTP/1.1"
        self.method = req_data.get("method", "GET")
        self.url_base = "/"

        raw_pairs = req_data.get("headers", [])
        self.raw_headers = {k: v for k, v in raw_pairs}
        self.headers = RequestHeaders(raw_pairs)

        host = req_data.get("host", "localhost")
        port = int(req_data.get("port", 8000))
        port2 = int(req_data.get("port2", port))
        listen_port = int(req_data.get("listen_port", port))

        req_host_hdr = self.headers.get(b"host")
        if req_host_hdr:
            req_host_str = _iso_decode(req_host_hdr)
            if ":" in req_host_str:
                url_host, url_port = req_host_str.split(":", 1)
            else:
                url_host, url_port = req_host_str, str(listen_port)
        else:
            url_host, url_port = host, str(listen_port)

        target = req_data.get("url", "/")
        self.request_path = target
        if target.startswith("http://") or target.startswith("https://"):
            self.url = target
        else:
            self.url = f"http://{url_host}:{url_port}{target}"
        self.url_parts = urlsplit(self.url)
        self.request_line = f"{self.method} {target} HTTP/1.1\r\n"

        body_b64 = req_data.get("body_b64", "")
        self.body = base64.b64decode(body_b64) if body_b64 else b""
        self.raw_input = io.BytesIO(self.body)

        self._GET = None
        self._POST = None
        self._cookies = None
        self._auth = None

        alt_host = "127.0.0.1" if host != "127.0.0.1" else "localhost"
        sub_names = ("", "www", "www1", "www2", "xn--n8j6ds53lwwkrqhv28a", "xn--lve-6lad")
        sub_prefix = lambda s: (host if not s or host == "127.0.0.1" else f"{s}.{host}")
        alt_prefix = lambda s: (alt_host if not s or alt_host == "127.0.0.1" else f"{s}.{alt_host}")
        primary_domains = {s: sub_prefix(s) for s in sub_names}
        alt_domains = {s: alt_prefix(s) for s in sub_names}
        config = {
            "browser_host": host,
            "server_host": host,
            "doc_root": self.doc_root,
            "alternate_hosts": {"alt": alt_host},
            "subdomains": set(sub_names),
            "not_subdomains": {"nonexistent"},
            "ports": {
                "http": [port, port2],
                "https": [port, port2],
                "https-public": [port],
                "h2": [port],
                "ws": [port],
                "wss": [port],
            },
            "domains": primary_domains,
            "hosts": {
                "": dict(primary_domains),
                "alt": dict(alt_domains),
            },
            "all_domains": {
                "": dict(primary_domains),
                "alt": dict(alt_domains),
            },
        }
        self.server = ServerEnv(self, config)

    @property
    def GET(self):
        if self._GET is None:
            md = MultiDict()
            for k, v in parse_qsl(self.url_parts.query, keep_blank_values=True):
                md.add(_iso_encode(k), _iso_encode(v))
            self._GET = md
        return self._GET

    @property
    def POST(self):
        if self._POST is None:
            md = MultiDict()
            ct = self.headers.get(b"content-type", b"").lower()
            if b"application/x-www-form-urlencoded" in ct or not ct:
                try:
                    for k, v in parse_qsl(_iso_decode(self.body), keep_blank_values=True):
                        md.add(_iso_encode(k), _iso_encode(v))
                except Exception:
                    pass
            self._POST = md
        return self._POST

    @property
    def cookies(self):
        if self._cookies is None:
            c = Cookies()
            for hdr in self.headers.get_list(b"cookie"):
                parser = BaseCookie()
                try:
                    parser.load(_iso_decode(hdr))
                except Exception:
                    continue
                for name, morsel in parser.items():
                    c.add(_iso_encode(name), CookieValue(morsel))
            self._cookies = c
        return self._cookies

    @property
    def auth(self):
        if self._auth is None:
            self._auth = Authentication(self.headers)
        return self._auth


class ResponseHeaders:
    """wptserve-compatible ordered multi-value response headers."""

    def __init__(self):
        self.data = []

    def _enc_pair(self, key, value):
        k = _iso_encode(key)
        if isinstance(value, int):
            v = str(value).encode("ascii")
        else:
            v = _iso_encode(value)
        return (k, v)

    def set(self, key, value):
        k, v = self._enc_pair(key, value)
        kl = k.lower()
        self.data = [(ek, ev) for ek, ev in self.data if ek.lower() != kl]
        self.data.append((k, v))

    def append(self, key, value=_MISSING):
        if value is _MISSING and isinstance(key, tuple) and len(key) == 2:
            key, value = key
        self.data.append(self._enc_pair(key, value))

    def get(self, key):
        kl = _iso_encode(key).lower()
        return [ev for ek, ev in self.data if ek.lower() == kl]

    def get_list(self, key):
        return self.get(key)

    def get_first(self, key, default=_MISSING):
        vals = self.get(key)
        if vals:
            return vals[0]
        if default is not _MISSING:
            return default
        raise KeyError(key)

    def __getitem__(self, key):
        vals = self.get(key)
        if not vals:
            raise KeyError(key)
        return vals

    def __setitem__(self, key, value):
        self.set(key, value)

    def __delitem__(self, key):
        kl = _iso_encode(key).lower()
        self.data = [(ek, ev) for ek, ev in self.data if ek.lower() != kl]

    def __contains__(self, key):
        kl = _iso_encode(key).lower()
        return any(ek.lower() == kl for ek, _ in self.data)

    def __iter__(self):
        return iter(self.data)

    def __len__(self):
        return len(self.data)

    def update(self, items):
        if isinstance(items, dict):
            for k, v in items.items():
                self.set(k, v)
        else:
            for k, v in items:
                self.append(k, v)


# Largest body a handler may stream through ResponseWriter.write().
MAX_STREAMED_BODY = 64 * 1024 * 1024


class ResponseWriter:
    def __init__(self, response):
        self._response = response
        self._status = None
        self._headers = []
        self._headers_complete = False
        self._body = bytearray()
        self.content_written = False
        self.status_written = False

    def encode(self, data):
        if isinstance(data, bytes):
            return data
        if isinstance(data, str):
            return data.encode(self._response.encoding)
        return _iso_encode(data)

    def write_status(self, code, message=None):
        self._status = int(code)
        self.status_written = True
        return True

    def write_header(self, name, value):
        if not self.status_written:
            self.write_status(200)
        self._headers.append((_iso_encode(name), _iso_encode(value)))
        return True

    def end_headers(self):
        self._headers_complete = True
        return True

    def write_content(self, data):
        if not self._headers_complete:
            self._response.write_status_headers()
        if data:
            self._body.extend(self.encode(data))
        self.content_written = True
        return True

    def write(self, data):
        if data:
            data = self.encode(data)
            # The body is sent in one piece when the handler returns, so a
            # handler that streams without end (fetch/api/resources/
            # huge-response.py writes 8 GB) would hold it all in memory.
            # Past the cap, answer as wptserve does for a closed connection:
            # False, and the handler stops writing.
            if len(self._body) + len(data) > MAX_STREAMED_BODY:
                return False
            self._body.extend(data)
        self.content_written = True
        return True

    def flush(self):
        return True


class Response:
    def __init__(self, request):
        self.request = request
        self._status = (200, None)
        self.headers = ResponseHeaders()
        self.content = []
        self.encoding = "utf8"
        self.add_required_headers = True
        self.close_connection = False
        self.send_body_for_head_request = False
        self.writer = ResponseWriter(self)

    @property
    def status(self):
        return self._status

    @status.setter
    def status(self, value):
        if isinstance(value, tuple):
            self._status = (int(value[0]), value[1] if len(value) > 1 else None)
        else:
            self._status = (int(value), None)

    @property
    def status_code(self):
        return self._status[0]

    @status_code.setter
    def status_code(self, value):
        self._status = (int(value), self._status[1])

    def set_cookie(self, name, value, path="/", domain=None, max_age=None,
                   expires=None, samesite=None, secure=False, httponly=False,
                   comment=None):
        if value is None:
            value = b""
            max_age = 0
            expires = timedelta(days=-1)
        name_s = _iso_decode(name)
        val_s = _iso_decode(value)
        months = ["jan", "feb", "mar", "apr", "may", "jun",
                  "jul", "aug", "sep", "oct", "nov", "dec"]
        if isinstance(expires, timedelta):
            expires = datetime.now(timezone.utc) + expires
        if expires is not None and hasattr(expires, "strftime"):
            expires = expires.strftime("%d %%s %Y %H:%M:%S GMT") % months[expires.month - 1]
        if max_age is not None:
            if hasattr(max_age, "total_seconds"):
                max_age = int(max_age.total_seconds())
            max_age = "%d" % int(max_age)
        m = Morsel()
        m.set(name_s, val_s, val_s)
        for k, v in (
            ("path", path),
            ("domain", domain),
            ("comment", comment),
            ("expires", expires),
            ("max-age", max_age),
            ("secure", secure),
            ("httponly", httponly),
            ("samesite", samesite),
        ):
            if v is not None and v is not False:
                m[k] = v
        self.headers.append(b"Set-Cookie", _iso_encode(m.OutputString()))

    def unset_cookie(self, name):
        name_s = _iso_decode(name)
        cookies = self.headers.get(b"Set-Cookie")
        parser = BaseCookie()
        for cookie in cookies:
            parser.load(_iso_decode(cookie))
        if name_s in parser:
            del self.headers[b"Set-Cookie"]
            for m in parser.values():
                if m.key != name_s:
                    self.headers.append(b"Set-Cookie", _iso_encode(m.OutputString()))

    def delete_cookie(self, name, path="/", domain=None):
        self.set_cookie(name, None, path=path, domain=domain, max_age=0,
                        expires=timedelta(days=-1))

    def write_status_headers(self):
        self.writer.write_status(*self.status)
        for k, v in self.headers:
            self.writer.write_header(k, v)
        self.writer.end_headers()

    def write_content(self):
        self.writer.write_content(_collect_body(self.content, self.encoding))

    def write(self):
        self.write_status_headers()
        self.write_content()

    def set_error(self, code, err=None):
        msg = "" if err is None else str(err)
        data = json.dumps({"error": {"code": int(code), "message": msg}})
        self.status = int(code)
        self.headers.set(b"Content-Type", b"application/json")
        self.content = data.encode("utf-8")


def _collect_body(content, encoding="utf8"):
    if content is None:
        return b""
    if isinstance(content, bytes):
        return content
    if isinstance(content, bytearray):
        return bytes(content)
    if isinstance(content, str):
        return content.encode(encoding)
    if hasattr(content, "read"):
        try:
            data = content.read()
        finally:
            try:
                content.close()
            except Exception:
                pass
        return _collect_body(data, encoding)
    out = bytearray()
    for item in content:
        if callable(item):
            item = item()
        if item:
            out.extend(_collect_body(item, encoding))
    return bytes(out)


_MODULE_CACHE = {}


def _load_handler(file_path):
    abs_path = os.path.abspath(file_path)
    try:
        mtime_ns = os.stat(abs_path).st_mtime_ns
    except OSError:
        mtime_ns = 0
    with _IMPORT_LOCK:
        cached = _MODULE_CACHE.get(abs_path)
        if cached is not None and cached[0] == mtime_ns:
            return cached[1]

        handler_dir = os.path.dirname(abs_path)
        added_dir = False
        if handler_dir and handler_dir not in sys.path:
            sys.path.insert(0, handler_dir)
            added_dir = True
        try:
            mod_name = f"_wpt_handler_{abs(hash(abs_path))}_{mtime_ns}"
            spec = importlib.util.spec_from_file_location(mod_name, abs_path)
            if spec is None or spec.loader is None:
                raise ImportError(f"Cannot load spec for {abs_path}")
            mod = importlib.util.module_from_spec(spec)
            spec.loader.exec_module(mod)
            main_fn = getattr(mod, "main", None)
            if main_fn is None:
                raise AttributeError(f"No main(request, response) in {abs_path}")
            _MODULE_CACHE[abs_path] = (mtime_ns, main_fn)
            return main_fn
        finally:
            if added_dir:
                try:
                    sys.path.remove(handler_dir)
                except ValueError:
                    pass


def _handle_one(req_data):
    doc_root = req_data.get("doc_root", "")
    _setup_sys_path(doc_root)
    _ensure_wptserve_shims()

    file_path = req_data["file"]
    request = Request(req_data)
    response = Response(request)

    try:
        main_fn = _load_handler(file_path)
        rv = main_fn(request, response)
    except Exception as exc:
        code = getattr(exc, "code", None)
        if isinstance(code, int) and 100 <= code <= 599:
            msg = getattr(exc, "message", str(exc)) or str(exc)
            return {
                "ok": True,
                "status": code,
                "headers": [["Content-Type", "text/plain"]],
                "body_b64": base64.b64encode(_iso_encode(msg)).decode("ascii"),
                "close_connection": False,
            }
        tb = traceback.format_exc()
        return {
            "ok": True,
            "status": 500,
            "headers": [["Content-Type", "text/plain; charset=utf-8"]],
            "body_b64": base64.b64encode(tb.encode("utf-8")).decode("ascii"),
            "close_connection": False,
        }

    if rv is not None:
        if isinstance(rv, tuple):
            if len(rv) == 3:
                status, headers, content = rv
                if status is not None:
                    response.status = status
                if headers:
                    response.headers.update(headers)
                if content is not None:
                    response.content = content
            elif len(rv) == 2:
                headers, content = rv
                if headers:
                    response.headers.update(headers)
                if content is not None:
                    response.content = content
            else:
                response.content = rv
        else:
            response.content = rv

    if response.writer.status_written or response.writer._headers_complete:
        status_code = response.writer._status if response.writer._status is not None else response.status[0]
        raw_headers = response.writer._headers
    else:
        status_code = response.status[0]
        raw_headers = list(response.headers)

    if response.writer.content_written:
        body = bytes(response.writer._body)
    else:
        body = _collect_body(response.content, response.encoding)

    headers_out = [[_iso_decode(k), _iso_decode(v)] for k, v in raw_headers]
    return {
        "ok": True,
        "status": int(status_code),
        "headers": headers_out,
        "body_b64": base64.b64encode(body).decode("ascii"),
        "close_connection": bool(response.close_connection),
    }


def _send_reply(reply):
    payload = json.dumps(reply) + "\n"
    with _OUT_LOCK:
        PROTO_OUT.write(payload)
        PROTO_OUT.flush()


def _dispatch(req_id, req_data):
    try:
        reply = _handle_one(req_data)
    except Exception:
        tb = traceback.format_exc()
        reply = {
            "ok": False,
            "status": 500,
            "headers": [["Content-Type", "text/plain; charset=utf-8"]],
            "body_b64": base64.b64encode(tb.encode("utf-8")).decode("ascii"),
            "close_connection": False,
        }
    if req_id is not None:
        reply["id"] = req_id
    _send_reply(reply)


def main():
    if len(sys.argv) > 1:
        _setup_sys_path(sys.argv[1])
    _ensure_wptserve_shims()

    with ThreadPoolExecutor(max_workers=16) as executor:
        for line in sys.stdin:
            line = line.strip()
            if not line:
                continue
            try:
                req_data = json.loads(line)
            except Exception:
                tb = traceback.format_exc()
                _send_reply({
                    "ok": False,
                    "status": 500,
                    "headers": [["Content-Type", "text/plain; charset=utf-8"]],
                    "body_b64": base64.b64encode(tb.encode("utf-8")).decode("ascii"),
                    "close_connection": False,
                })
                continue
            req_id = req_data.get("id")
            executor.submit(_dispatch, req_id, req_data)


if __name__ == "__main__":
    main()
