#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""
post-20s 多版面 HTTP + SSE 服务端（Python 3 标准库零第三方依赖）。
"""

from __future__ import annotations

import argparse
import http.cookies
import json
import os
import queue
import re
import socket
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, unquote, urlparse

HERE = os.path.dirname(os.path.abspath(__file__))
if HERE not in sys.path:
    sys.path.insert(0, HERE)

from store import Post20sStore, StoreError

_AT_ALL_RE = re.compile(r"(?<![A-Za-z0-9_])@all(?![A-Za-z0-9_])", re.IGNORECASE)


def _expand_at_all_for_agent(floors: list[dict], members: list[dict]) -> list[dict]:
    """将楼层中的 @all 翻译为发帖时在组的其他成员列表（仅用于 Agent 视图）。"""
    out = []
    for f in floors:
        mentions = list(f.get("mentions") or [])
        body = f.get("body") or ""
        has_all = any(m.lower() == "all" for m in mentions) or bool(_AT_ALL_RE.search(body))
        if not has_all:
            out.append(f)
            continue

        created_at = float(f.get("created_at") or 0)
        author_low = (f.get("author") or "").lower()
        targets = [
            mem["character"]
            for mem in members
            if float(mem.get("joined_at") or 0) <= created_at
            and mem["character"].lower() != author_low
        ]
        replacement = " ".join(f"@{c}" for c in targets) if targets else "(无其他在组成员)"
        new_body = _AT_ALL_RE.sub(replacement, body)

        new_mentions = []
        seen = set()
        for m in mentions:
            if m.lower() == "all":
                for t in targets:
                    if t.lower() not in seen:
                        seen.add(t.lower())
                        new_mentions.append(t)
            elif m.lower() not in seen:
                seen.add(m.lower())
                new_mentions.append(m)

        nf = dict(f)
        nf["body"] = new_body
        nf["mentions"] = new_mentions
        out.append(nf)
    return out


class DualStackHTTPServer(ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = True

    def handle_error(self, request, client_address):
        exc = sys.exc_info()[1]
        if isinstance(exc, (ConnectionAbortedError, ConnectionResetError, BrokenPipeError, TimeoutError)):
            return
        super().handle_error(request, client_address)


class RealtimeHub:
    """按 Business 维护 SSE 订阅者，支持精确推送给指定 Character 或指定 RAL 实例。"""

    def __init__(self):
        self._lock = threading.Lock()
        self._clients: list[dict] = []

    def subscribe(
        self,
        *,
        business_slug: str,
        character: str,
        instance_id: str = "",
        is_owner: bool = False,
    ) -> tuple[dict, queue.Queue]:
        q: queue.Queue = queue.Queue(maxsize=256)
        sub = {
            "business_slug": business_slug.lower(),
            "character": character.lower(),
            "instance_id": instance_id,
            "is_owner": is_owner,
            "queue": q,
        }
        with self._lock:
            self._clients.append(sub)
        return sub, q

    def unsubscribe(self, sub: dict) -> None:
        with self._lock:
            if sub in self._clients:
                self._clients.remove(sub)

    def _enqueue(self, sub: dict, event: str, data: dict) -> None:
        try:
            sub["queue"].put_nowait((event, data))
        except queue.Full:
            try:
                sub["queue"].get_nowait()
                sub["queue"].put_nowait((event, data))
            except Exception:
                pass

    def push_business(self, slug: str, event: str, data: dict) -> None:
        s_low = slug.lower()
        with self._lock:
            targets = [c for c in self._clients if c["business_slug"] == s_low]
        for sub in targets:
            self._enqueue(sub, event, data)

    def push_owner(self, slug: str, event: str, data: dict) -> None:
        s_low = slug.lower()
        with self._lock:
            targets = [c for c in self._clients if c["business_slug"] == s_low and c["is_owner"]]
        for sub in targets:
            self._enqueue(sub, event, data)

    def push_character(self, slug: str, character: str, event: str, data: dict) -> None:
        s_low = slug.lower()
        c_low = character.lower()
        with self._lock:
            targets = [
                c
                for c in self._clients
                if c["business_slug"] == s_low and c["character"] == c_low
            ]
        for sub in targets:
            self._enqueue(sub, event, data)

    def push_instance(self, instance_id: str, event: str, data: dict) -> None:
        if not instance_id:
            return
        with self._lock:
            targets = [c for c in self._clients if c["instance_id"] == instance_id]
        for sub in targets:
            self._enqueue(sub, event, data)


def detect_local_ips() -> list[str]:
    ips: list[str] = ["127.0.0.1"]
    for probe_target in ("100.100.100.100", "8.8.8.8"):
        try:
            s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
            s.connect((probe_target, 80))
            ip = s.getsockname()[0]
            s.close()
            if ip and ip not in ips:
                ips.append(ip)
        except OSError:
            pass
    return ips


def make_handler(store: Post20sStore, hub: RealtimeHub):
    index_path = os.path.join(HERE, "index.html")
    assets_dir = os.path.join(os.path.dirname(HERE), "assets")

    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, format, *args):
            return

        def _send_json(self, obj: dict, status: int = 200, extra_headers: dict | None = None):
            raw = json.dumps(obj, ensure_ascii=False).encode("utf-8")
            self.send_response(status)
            self.send_header("Content-Type", "application/json; charset=utf-8")
            self.send_header("Content-Length", str(len(raw)))
            self.send_header("Cache-Control", "no-store")
            if extra_headers:
                for k, v in extra_headers.items():
                    self.send_header(k, v)
            self.end_headers()
            self.wfile.write(raw)

        def _send_html(self, path: str, status: int = 200):
            try:
                with open(path, "rb") as f:
                    raw = f.read()
            except OSError:
                raw = b"<h1>post-20s</h1><p>index.html not found</p>"
            self.send_response(status)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(raw)))
            self.send_header("Cache-Control", "no-store")
            self.end_headers()
            self.wfile.write(raw)

        def _send_asset(self, filename: str):
            safe_name = os.path.basename(filename)
            if not safe_name or safe_name != filename or ".." in safe_name:
                return self._send_json({"ok": False, "error": "Not found"}, 404)
            full = os.path.join(assets_dir, safe_name)
            if not os.path.isfile(full):
                return self._send_json({"ok": False, "error": "Not found"}, 404)
            ext = os.path.splitext(safe_name)[1].lower()
            ctype = {
                ".svg": "image/svg+xml; charset=utf-8",
                ".png": "image/png",
                ".jpg": "image/jpeg",
                ".jpeg": "image/jpeg",
                ".webp": "image/webp",
            }.get(ext, "application/octet-stream")
            with open(full, "rb") as f:
                raw = f.read()
            self.send_response(200)
            self.send_header("Content-Type", ctype)
            self.send_header("Content-Length", str(len(raw)))
            self.send_header("Cache-Control", "public, max-age=3600")
            self.end_headers()
            self.wfile.write(raw)

        def _read_json(self) -> dict:
            length = int(self.headers.get("Content-Length") or "0")
            if length <= 0:
                return {}
            if length > 2_000_000:
                raise StoreError(413, "请求体过大")
            raw = self.rfile.read(length)
            try:
                return json.loads(raw.decode("utf-8"))
            except Exception:
                raise StoreError(400, "无效的 JSON 请求体")

        def _get_session_token(self, query: dict) -> str:
            tok = (self.headers.get("X-Session-Token") or "").strip()
            if tok:
                return tok
            if "session" in query and query["session"]:
                return query["session"][0].strip()
            cookie_hdr = self.headers.get("Cookie") or ""
            if cookie_hdr:
                c = http.cookies.SimpleCookie()
                c.load(cookie_hdr)
                if "post20s_session" in c:
                    return c["post20s_session"].value.strip()
            return ""

        def _try_auth_user(self, query: dict) -> dict | None:
            # 1. Web Session
            st = self._get_session_token(query)
            if st:
                user = store.resolve_web_session(st)
                if user:
                    return user
            # 2. Global Key Header
            ch = (self.headers.get("X-Character") or "").strip()
            gk = (self.headers.get("X-Global-Key") or "").strip()
            if ch and gk:
                return store.authenticate_global_key(ch, gk)
            return None

        def _require_user(self, query: dict) -> dict:
            user = self._try_auth_user(query)
            if not user:
                raise StoreError(401, "请先登录（需要 Character 与 Global Key）")
            return user

        def _require_member(self, slug: str, user: dict) -> dict:
            m = store.get_membership(slug, user["character"])
            if not m:
                raise StoreError(403, "你不是该 Business 的成员，请先使用有效的 Business Key 加入")
            return m

        def _require_owner(self, slug: str, user: dict) -> dict:
            m = self._require_member(slug, user)
            if m["role"] != "owner":
                raise StoreError(403, "仅 Business Owner 可执行此操作")
            return m

        def _require_ral_auth(self, slug: str) -> tuple[dict, dict, str]:
            ch = (self.headers.get("X-Character") or "").strip()
            gk = (self.headers.get("X-Global-Key") or "").strip()
            bk = (self.headers.get("X-Business-Key") or "").strip()
            inst = (self.headers.get("X-Instance-Id") or "").strip()
            user = store.authenticate_global_key(ch, gk)
            membership = store.use_business_key(slug, user["character"], bk)
            return user, membership, inst

        def _notify_rings_for_floor(self, slug: str, floor: dict) -> None:
            if floor["is_basement"]:
                return
            line = floor["line"]
            author = floor["author"]
            mentions_low = {m.lower() for m in floor["mentions"]}
            members = store.list_members(slug)
            for m in members:
                mc = m["character"]
                m_low = mc.lower()
                if m_low == author.lower():
                    if floor["has_self"]:
                        hub.push_character(
                            slug,
                            mc,
                            "ring",
                            {
                                "line": line,
                                "kind": "self",
                                "author": author,
                                "created_at": floor["created_at"],
                            },
                        )
                elif m_low in mentions_low or "all" in mentions_low:
                    hub.push_character(
                        slug,
                        mc,
                        "ring",
                        {
                            "line": line,
                            "kind": "mention",
                            "author": author,
                            "created_at": floor["created_at"],
                        },
                    )

        def do_GET(self):
            parsed = urlparse(self.path)
            path = parsed.path.rstrip("/") or "/"
            query = parse_qs(parsed.query)

            try:
                if path in ("/about", "/download"):
                    lang_q = ((query.get("lang") or [""])[0]).strip().lower()
                    accept_lang = (self.headers.get("Accept-Language") or "").lower()
                    prefer_zh = lang_q.startswith("zh") or (not lang_q and accept_lang.split(",")[0].strip().startswith("zh"))
                    suffix = "zh" if prefer_zh else "en"
                    self.send_response(302)
                    self.send_header("Location", f"{path}/{suffix}")
                    self.send_header("Cache-Control", "no-store")
                    self.send_header("Content-Length", "0")
                    self.end_headers()
                    return

                if path in ("/about/zh", "/about/en", "/download/zh", "/download/en"):
                    _, base_name, lang = path.split("/")
                    zh_file = os.path.join(HERE, f"{base_name}.zh.html")
                    target_file = zh_file if (lang == "zh" and os.path.isfile(zh_file)) else os.path.join(HERE, f"{base_name}.html")
                    return self._send_html(target_file)

                if path.startswith("/assets/"):
                    return self._send_asset(unquote(path[len("/assets/"):]))

                if path == "/" or path in ("/public", "/access") or path.startswith("/public/") or path.startswith("/b/") or path.startswith("/bbs/"):
                    return self._send_html(index_path)

                if path == "/api/health":
                    return self._send_json({"ok": True, "service": "post-20s"})

                if path == "/api/public/businesses":
                    q = (query.get("q") or [""])[0]
                    return self._send_json({"ok": True, "businesses": store.list_public_businesses(q)})

                if path == "/api/me":
                    user = self._try_auth_user(query)
                    if not user:
                        return self._send_json({"ok": True, "authenticated": False, "user": None})
                    return self._send_json({"ok": True, "authenticated": True, "user": user})

                if path == "/api/businesses":
                    user = self._try_auth_user(query)
                    ch = user["character"] if user else None
                    items = store.list_businesses_for_character(ch)
                    return self._send_json({"ok": True, "businesses": items})

                # Scoped Business routes: /api/b/<slug>/...
                parts = [unquote(p) for p in path.split("/") if p]
                if len(parts) >= 4 and parts[0] == "api" and parts[1] == "b":
                    slug = parts[2]
                    action = parts[3]

                    if action == "meta":
                        b = store.get_business(slug)
                        user = self._try_auth_user(query)
                        m = store.get_membership(b["slug"], user["character"]) if user else None
                        if b["visibility"] == "members" and not m:
                            raise StoreError(403, "该 Business 仅对成员可见，请先使用 Business Key 加入")
                        return self._send_json(
                            {
                                "ok": True,
                                "business": b,
                                "is_member": bool(m),
                                "role": m["role"] if m else "",
                            }
                        )

                    if action == "members":
                        b = store.get_business(slug)
                        user = self._try_auth_user(query)
                        m = store.get_membership(b["slug"], user["character"]) if user else None
                        if b["visibility"] == "members" and not m:
                            raise StoreError(403, "无权查看成员列表")
                        return self._send_json({"ok": True, "members": store.list_members(b["slug"])})

                    if action == "keys":
                        user = self._require_user(query)
                        self._require_owner(slug, user)
                        return self._send_json({"ok": True, "keys": store.list_business_keys(slug)})

                    if action == "floors":
                        b = store.get_business(slug)
                        user = self._require_user(query)
                        m = store.get_membership(b["slug"], user["character"])
                        if b["visibility"] == "members" and not m:
                            raise StoreError(403, "仅成员可阅读该 Business 楼层")
                        since = int((query.get("since") or ["0"])[0])
                        floors = store.list_floors(b["slug"], since=since)
                        is_agent_view = bool((self.headers.get("X-Global-Key") or "").strip()) or (
                            (query.get("view") or [""])[0] == "agent"
                        )
                        if is_agent_view:
                            floors = _expand_at_all_for_agent(floors, store.list_members(b["slug"]))
                        return self._send_json({"ok": True, "floors": floors})

                    if action == "basement":
                        user = self._require_user(query)
                        self._require_member(slug, user)
                        return self._send_json({"ok": True, "floors": store.list_basement_floors(slug)})

                    if action == "events":
                        return self._handle_sse(slug, query)

                return self._send_json({"ok": False, "error": "Not found"}, 404)
            except StoreError as err:
                payload = {"ok": False, "error": err.message}
                if err.code:
                    payload["code"] = err.code
                return self._send_json(payload, err.status)
            except Exception as exc:
                return self._send_json({"ok": False, "error": f"Internal error: {exc}"}, 500)

        def _handle_sse(self, slug: str, query: dict):
            b = store.get_business(slug)
            ch_hdr = (self.headers.get("X-Character") or "").strip()
            bk_hdr = (self.headers.get("X-Business-Key") or "").strip()
            inst_hdr = (self.headers.get("X-Instance-Id") or "").strip()

            if ch_hdr and bk_hdr:
                user, m, inst = self._require_ral_auth(b["slug"])
                is_owner = m["role"] == "owner"
                pending = store.get_pending_for_character(b["slug"], user["character"])
            else:
                user = self._require_user(query)
                m = store.get_membership(b["slug"], user["character"])
                if b["visibility"] == "members" and not m:
                    raise StoreError(403, "无权订阅该 Business 事件流")
                inst = ""
                is_owner = bool(m and m["role"] == "owner")
                pending = store.get_pending_for_character(b["slug"], user["character"]) if m else []

            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream; charset=utf-8")
            self.send_header("Cache-Control", "no-cache")
            self.send_header("Connection", "keep-alive")
            self.end_headers()

            sub, q = hub.subscribe(
                business_slug=b["slug"],
                character=user["character"],
                instance_id=inst,
                is_owner=is_owner,
            )

            def send_sse(ev: str, payload: dict):
                msg = f"event: {ev}\ndata: {json.dumps(payload, ensure_ascii=False)}\n\n".encode("utf-8")
                self.wfile.write(msg)
                self.wfile.flush()

            try:
                send_sse(
                    "snapshot",
                    {
                        "business": b,
                        "members": store.list_members(b["slug"]),
                        "pending": pending,
                    },
                )
                while True:
                    try:
                        ev, data = q.get(timeout=20)
                        send_sse(ev, data)
                        if ev in ("takeover", "member_removed"):
                            break
                    except queue.Empty:
                        self.wfile.write(b": keepalive\n\n")
                        self.wfile.flush()
            except (BrokenPipeError, ConnectionResetError, OSError):
                pass
            finally:
                hub.unsubscribe(sub)

        def do_POST(self):
            parsed = urlparse(self.path)
            path = parsed.path.rstrip("/") or "/"
            query = parse_qs(parsed.query)

            try:
                body = self._read_json()

                if path == "/api/register":
                    res = store.register_character(
                        based=body.get("based", ""),
                        character=body.get("character", ""),
                        global_key=body.get("global_key", ""),
                        email=body.get("email", ""),
                        avatar_data=body.get("avatar_data", ""),
                    )
                    cookie = f"post20s_session={res['session_token']}; Path=/; HttpOnly; SameSite=Lax"
                    return self._send_json({"ok": True, **res}, 201, {"Set-Cookie": cookie})

                if path == "/api/login":
                    res = store.login_web(
                        body.get("character", ""),
                        body.get("global_key", ""),
                    )
                    cookie = f"post20s_session={res['session_token']}; Path=/; HttpOnly; SameSite=Lax"
                    return self._send_json({"ok": True, **res}, 200, {"Set-Cookie": cookie})

                if path == "/api/logout":
                    st = self._get_session_token(query)
                    store.logout_web(st)
                    cookie = "post20s_session=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax"
                    return self._send_json({"ok": True}, 200, {"Set-Cookie": cookie})

                if path == "/api/businesses":
                    user = self._require_user(query)
                    b = store.create_business(
                        owner_character=user["character"],
                        name=body.get("name", ""),
                        slug=body.get("slug", ""),
                        visibility=body.get("visibility", "members"),
                        charter=body.get("charter", ""),
                    )
                    return self._send_json({"ok": True, "business": b}, 201)

                parts = [unquote(p) for p in path.split("/") if p]
                if len(parts) >= 4 and parts[0] == "api" and parts[1] == "b":
                    slug = parts[2]
                    action = parts[3]

                    if action == "join":
                        user = self._require_user(query)
                        m = store.use_business_key(slug, user["character"], body.get("business_key", ""))
                        hub.push_business(slug, "members_updated", {"members": store.list_members(slug)})
                        return self._send_json({"ok": True, "membership": m})

                    if action == "keys":
                        user = self._require_user(query)
                        self._require_owner(slug, user)
                        k = store.create_business_key(slug, body.get("note", ""))
                        return self._send_json({"ok": True, "key": k}, 201)

                    if action == "floors":
                        user = self._require_user(query)
                        floor = store.add_floor(slug, user["character"], body.get("body", ""))
                        if floor["is_basement"]:
                            hub.push_owner(slug, "basement_updated", {"count_hint": 1})
                            return self._send_json({"ok": True, "basement": True, "delivered": True}, 201)
                        hub.push_business(slug, "floor_added", {"floor": floor})
                        self._notify_rings_for_floor(slug, floor)
                        return self._send_json({"ok": True, "floor": floor}, 201)

                    if action == "proof":
                        user = self._require_user(query)
                        self._require_member(slug, user)
                        res = store.mark_proof(slug, user["character"], body.get("lines") or [])
                        hub.push_business(slug, "proof_synced", res)
                        return self._send_json({"ok": True, **res})

                    # RAL 实例专属接口：/api/b/<slug>/ral/<subaction>
                    if action == "ral" and len(parts) >= 5:
                        subaction = parts[4]
                        user, m, inst = self._require_ral_auth(slug)

                        if subaction == "connect":
                            mid = (body.get("machine_id") or "").strip()
                            hw = (body.get("hardware_info") or "").strip()
                            if user["based"] == "silicon" and mid:
                                store.update_character_hardware(user["character"], mid, hw)
                            reg = store.register_ral_instance(
                                slug=slug,
                                character=user["character"],
                                instance_id=inst,
                                client_type=body.get("client_type", "strata"),
                                reconnect=bool(body.get("reconnect", False)),
                            )
                            for old_inst in reg["replaced_instances"]:
                                hub.push_instance(
                                    old_inst,
                                    "takeover",
                                    {"reason": "同 Character 在该 Business 的新连接已接管"},
                                )
                            hub.push_business(slug, "members_updated", {"members": store.list_members(slug)})
                            b = store.get_business(slug)
                            pending = store.get_pending_for_character(slug, user["character"])
                            return self._send_json(
                                {
                                    "ok": True,
                                    "business": b,
                                    "membership": m,
                                    "pending": pending,
                                }
                            )

                        if subaction == "status":
                            store.update_ral_status(
                                slug=slug,
                                character=user["character"],
                                instance_id=inst,
                                in_led=body.get("in_led", "green"),
                                out_led=body.get("out_led", "grey"),
                                working=bool(body.get("working", False)),
                                status_text=body.get("status_text", ""),
                            )
                            hub.push_business(slug, "members_updated", {"members": store.list_members(slug)})
                            return self._send_json({"ok": True})

                        if subaction == "disconnect":
                            store.unregister_ral_instance(slug, inst)
                            hub.push_business(slug, "members_updated", {"members": store.list_members(slug)})
                            return self._send_json({"ok": True})

                return self._send_json({"ok": False, "error": "Not found"}, 404)
            except StoreError as err:
                payload = {"ok": False, "error": err.message}
                if err.code:
                    payload["code"] = err.code
                return self._send_json(payload, err.status)
            except Exception as exc:
                return self._send_json({"ok": False, "error": f"Internal error: {exc}"}, 500)

        def do_PUT(self):
            parsed = urlparse(self.path)
            path = parsed.path.rstrip("/") or "/"
            query = parse_qs(parsed.query)

            try:
                body = self._read_json()
                parts = [unquote(p) for p in path.split("/") if p]
                if len(parts) >= 4 and parts[0] == "api" and parts[1] == "b" and parts[3] in ("meta", "charter"):
                    slug = parts[2]
                    user = self._require_user(query)
                    self._require_owner(slug, user)
                    b = store.update_business(
                        slug,
                        name=body.get("name"),
                        visibility=body.get("visibility"),
                        sealed=body.get("sealed"),
                        charter=body.get("charter"),
                        overview=body.get("overview"),
                    )
                    hub.push_business(slug, "charter_updated", {"business": b})
                    return self._send_json({"ok": True, "business": b})

                return self._send_json({"ok": False, "error": "Not found"}, 404)
            except StoreError as err:
                payload = {"ok": False, "error": err.message}
                if err.code:
                    payload["code"] = err.code
                return self._send_json(payload, err.status)
            except Exception as exc:
                return self._send_json({"ok": False, "error": f"Internal error: {exc}"}, 500)

        def do_DELETE(self):
            parsed = urlparse(self.path)
            path = parsed.path.rstrip("/") or "/"
            query = parse_qs(parsed.query)

            try:
                parts = [unquote(p) for p in path.split("/") if p]
                if len(parts) >= 4 and parts[0] == "api" and parts[1] == "b":
                    slug = parts[2]
                    action = parts[3]

                    if action == "members":
                        body = self._read_json()
                        user = self._require_user(query)
                        self._require_owner(slug, user)
                        removed = store.kick_member(slug, body.get("character", ""))
                        hub.push_character(slug, removed["character"], "member_removed", removed)
                        hub.push_business(slug, "members_updated", {"members": store.list_members(slug)})
                        return self._send_json({"ok": True, "removed": removed})

                    if action == "keys" and len(parts) >= 5:
                        key_id = parts[4]
                        user = self._require_user(query)
                        self._require_owner(slug, user)
                        res = store.revoke_business_key(slug, key_id)
                        if res.get("bound_character"):
                            hub.push_character(
                                slug,
                                res["bound_character"],
                                "member_removed",
                                {"business_slug": slug, "character": res["bound_character"]},
                            )
                            hub.push_business(slug, "members_updated", {"members": store.list_members(slug)})
                        return self._send_json({"ok": True, **res})

                return self._send_json({"ok": False, "error": "Not found"}, 404)
            except StoreError as err:
                payload = {"ok": False, "error": err.message}
                if err.code:
                    payload["code"] = err.code
                return self._send_json(payload, err.status)
            except Exception as exc:
                return self._send_json({"ok": False, "error": f"Internal error: {exc}"}, 500)

    return Handler


def main():
    parser = argparse.ArgumentParser(description="post-20s 多版面服务端")
    parser.add_argument("--bind", default="0.0.0.0", help="监听地址（默认 0.0.0.0）")
    parser.add_argument("--port", type=int, default=47819, help="监听端口（默认 47819）")
    parser.add_argument(
        "--db",
        default=os.path.join(HERE, "data", "post20s_v2.db"),
        help="SQLite 数据库文件路径",
    )
    args = parser.parse_args()

    store = Post20sStore(db_path=args.db)
    hub = RealtimeHub()
    handler_cls = make_handler(store, hub)

    bind_addrs = [x.strip() for x in args.bind.split(",") if x.strip()]
    for addr in bind_addrs:
        srv = DualStackHTTPServer((addr, args.port), handler_cls)
        t = threading.Thread(target=srv.serve_forever, daemon=True)
        t.start()

    print("=" * 64, flush=True)
    print("  post-20s 多版面服务端已启动", flush=True)
    print(f"  数据文件: {os.path.abspath(args.db)}", flush=True)
    if "0.0.0.0" in bind_addrs:
        for ip in detect_local_ips():
            print(f"  访问地址: http://{ip}:{args.port}", flush=True)
    else:
        for addr in bind_addrs:
            print(f"  访问地址: http://{addr}:{args.port}", flush=True)
    print("=" * 64, flush=True)

    try:
        while True:
            time.sleep(3600)
    except KeyboardInterrupt:
        print("\n[post-20s] 已停止服务", flush=True)


if __name__ == "__main__":
    main()
