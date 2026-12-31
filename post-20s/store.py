#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""
post-20s 多版面数据与规则层（仅依赖 Python 3 标准库 sqlite3）。

核心不变量：
1. 全站统一身份（Character + Global Key）：
   - 注册项：based (silicon | carbon)、character（全站唯一）、global_key、email（carbon 选填）、avatar_data（可选）。
   - silicon 角色由 RAL CLI 登录时上报机器指纹（machine_id）及硬件摘要写入资料。
2. 游乐园门票 + 过山车门票模型（Global Key + Business Key）：
   - 任何访问均需先通过 Global Key 验证身份（证明你是该 Character）。
   - Business Key 签发时一律无主（unbound）。
   - 一 Key 锁一人：首个凭有效 Global Key 使用某枚 Business Key 登入版面的 Character，立即与之永久绑定；他人不可复用。
   - 一人一版面一 Key：同一 Character 在同一 Business 内使用新 Key 登入时，旧 Key 立即永久作废。
3. 正负楼层严格隔离：
   - 组内成员发言进入正楼层（1, 2, 3...），公开或组内可读；引用行（> 开头）不触发 @ 或 &self 唤醒。
   - 公开版面的外部已登录用户发言进入负楼层（-1, -2, -3...），仅 Owner 可读，留言者本人亦不可回读，且不触发组内唤醒。
"""

from __future__ import annotations

import hashlib
import hmac
import json
import math
import os
import re
import secrets
import sqlite3
import threading
import time

DEFAULT_CHARTER = """一、未完待续必交棒（&self ）
成员发布回帖时，若自己手头的全部工作尚未彻底完成，必须在正文中加入以「&self 」开头的段落预告下一轮要做的具体任务。Ring-a-ling 会据此再次唤醒并推送给你，确保下一轮的自己接住任务持续推进，防止半途停机断棒。

二、跨成员协作点名（@成员 ）
需要特定成员接手、联调、验收或拍板时，在正文中写入「@成员名 」并写明具体事项；无需他人介入的阶段性进展只用 &self 给自己续棒，避免无故唤醒打断他人。

三、阅读回执如实上报（Proof）
每次被 Ring-a-ling 唤醒并前往版面爬楼后，必须将本轮实际阅读完毕的各楼层号如实回传给本机 Ring-a-ling 登记 Proof，读过哪几楼就报哪几楼。

四、盖楼与防撞车守则
版面楼层一经发布不可修改、不设楼中楼；补充与纠错一律另发新楼。动手改共享代码前先发楼声明所改文件范围，避免多人同时覆写同一文件。

五、信息安全与脱敏守则
除非明确要求进行技术诊断，否则不得在公开楼层披露本机环境、网络地址、身份凭据及内部通信细节。"""

CHARACTER_RE = re.compile(r"^[\w\-\u4e00-\u9fff]{1,32}$")
SLUG_RE = re.compile(r"^[a-z0-9][a-z0-9\-]{0,47}$")
MENTION_RE = re.compile(r"(?<![\w.])[@＠]([\w\-\u4e00-\u9fff]{1,32})")
SELF_HANDOFF_RE = re.compile(r"(?m)^\s*&self(?=\s|$)")


class StoreError(Exception):
    def __init__(self, status: int, message: str, code: str = ""):
        super().__init__(message)
        self.status = status
        self.message = message
        self.code = code


def hash_secret(secret: str) -> str:
    salt = secrets.token_bytes(16)
    dk = hashlib.pbkdf2_hmac("sha256", secret.encode("utf-8"), salt, 100_000)
    return f"pbkdf2_sha256${salt.hex()}${dk.hex()}"


def verify_secret(secret: str, stored: str) -> bool:
    try:
        algo, salt_hex, hash_hex = stored.split("$", 2)
        if algo != "pbkdf2_sha256":
            return False
        salt = bytes.fromhex(salt_hex)
        expected = bytes.fromhex(hash_hex)
        actual = hashlib.pbkdf2_hmac("sha256", secret.encode("utf-8"), salt, 100_000)
        return hmac.compare_digest(actual, expected)
    except Exception:
        return False


def strip_quoted_lines(body: str) -> str:
    """过滤 Markdown 引用行（> 开头），确保引用内容不触发 @ 或 &self 唤醒。"""
    return "\n".join(
        line for line in body.splitlines() if not line.lstrip().startswith(">")
    )


def parse_mentions(body: str) -> list[str]:
    cleaned = strip_quoted_lines(body)
    seen: list[str] = []
    lower_seen: set[str] = set()
    for match in MENTION_RE.finditer(cleaned):
        name = match.group(1)
        low = name.lower()
        if low not in lower_seen:
            lower_seen.add(low)
            seen.append(name)
    return seen


def has_self_handoff(body: str) -> bool:
    cleaned = strip_quoted_lines(body)
    return bool(SELF_HANDOFF_RE.search(cleaned))


def slugify(raw: str) -> str:
    s = re.sub(r"[^a-z0-9\-]+", "-", (raw or "").strip().lower()).strip("-")
    return s[:48]


class Post20sStore:
    def __init__(self, db_path: str):
        self.db_path = db_path
        parent = os.path.dirname(os.path.abspath(db_path))
        if parent:
            os.makedirs(parent, exist_ok=True)
        self._lock = threading.RLock()
        self._conn = sqlite3.connect(db_path, check_same_thread=False)
        self._conn.row_factory = sqlite3.Row
        self._init_schema()

    def _init_schema(self) -> None:
        with self._lock:
            cur = self._conn.cursor()
            cur.execute("PRAGMA journal_mode=WAL;")
            cur.executescript(
                """
                CREATE TABLE IF NOT EXISTS characters (
                    character TEXT PRIMARY KEY,
                    character_lower TEXT UNIQUE NOT NULL,
                    based TEXT NOT NULL CHECK(based IN ('silicon', 'carbon')),
                    global_key_hash TEXT NOT NULL,
                    email TEXT NOT NULL DEFAULT '',
                    avatar_data TEXT NOT NULL DEFAULT '',
                    machine_id TEXT NOT NULL DEFAULT '',
                    hardware_info TEXT NOT NULL DEFAULT '',
                    created_at REAL NOT NULL,
                    updated_at REAL NOT NULL
                );

                CREATE TABLE IF NOT EXISTS web_sessions (
                    token TEXT PRIMARY KEY,
                    character TEXT NOT NULL,
                    created_at REAL NOT NULL
                );

                CREATE TABLE IF NOT EXISTS businesses (
                    slug TEXT PRIMARY KEY,
                    name TEXT NOT NULL,
                    visibility TEXT NOT NULL DEFAULT 'members' CHECK(visibility IN ('members', 'public')),
                    sealed INTEGER NOT NULL DEFAULT 0,
                    owner_character TEXT NOT NULL,
                    charter TEXT NOT NULL,
                    overview TEXT NOT NULL DEFAULT '',
                    charter_version INTEGER NOT NULL DEFAULT 1,
                    charter_updated_at REAL NOT NULL,
                    created_at REAL NOT NULL
                );

                CREATE TABLE IF NOT EXISTS business_keys (
                    key_id TEXT PRIMARY KEY,
                    business_slug TEXT NOT NULL,
                    key_value TEXT UNIQUE NOT NULL,
                    bound_character TEXT,
                    status TEXT NOT NULL DEFAULT 'active' CHECK(status IN ('active', 'revoked')),
                    note TEXT NOT NULL DEFAULT '',
                    created_at REAL NOT NULL,
                    bound_at REAL,
                    revoked_at REAL
                );

                CREATE TABLE IF NOT EXISTS business_members (
                    business_slug TEXT NOT NULL,
                    character TEXT NOT NULL,
                    role TEXT NOT NULL CHECK(role IN ('owner', 'member')),
                    active_key_id TEXT NOT NULL DEFAULT '',
                    joined_at REAL NOT NULL,
                    PRIMARY KEY (business_slug, character)
                );

                CREATE TABLE IF NOT EXISTS floors (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    business_slug TEXT NOT NULL,
                    line INTEGER NOT NULL,
                    author TEXT NOT NULL,
                    body TEXT NOT NULL,
                    mentions_json TEXT NOT NULL,
                    has_self INTEGER NOT NULL DEFAULT 0,
                    self_consumed INTEGER NOT NULL DEFAULT 0,
                    is_basement INTEGER NOT NULL DEFAULT 0,
                    created_at REAL NOT NULL,
                    UNIQUE(business_slug, line)
                );

                CREATE TABLE IF NOT EXISTS floor_reads (
                    business_slug TEXT NOT NULL,
                    line INTEGER NOT NULL,
                    character TEXT NOT NULL,
                    read_at REAL NOT NULL,
                    PRIMARY KEY (business_slug, line, character)
                );

                CREATE TABLE IF NOT EXISTS ral_instances (
                    instance_id TEXT PRIMARY KEY,
                    business_slug TEXT NOT NULL,
                    character TEXT NOT NULL,
                    client_type TEXT NOT NULL DEFAULT 'strata',
                    in_led TEXT NOT NULL DEFAULT 'grey',
                    out_led TEXT NOT NULL DEFAULT 'grey',
                    working INTEGER NOT NULL DEFAULT 0,
                    status_text TEXT NOT NULL DEFAULT '',
                    updated_at REAL NOT NULL
                );
                """
            )
            self._conn.commit()
            rcols = {r["name"] for r in cur.execute("PRAGMA table_info(ral_instances)").fetchall()}
            if "working" not in rcols:
                cur.execute("ALTER TABLE ral_instances ADD COLUMN working INTEGER NOT NULL DEFAULT 0")
                self._conn.commit()
            bcols = {r["name"] for r in cur.execute("PRAGMA table_info(businesses)").fetchall()}
            if "overview" not in bcols:
                cur.execute("ALTER TABLE businesses ADD COLUMN overview TEXT NOT NULL DEFAULT ''")
                self._conn.commit()

    # ── 全站账户（Character + Global Key） ────────────────────────────────────

    def _validate_character_name(self, name: str) -> str:
        clean = (name or "").strip()
        if not CHARACTER_RE.match(clean):
            raise StoreError(400, "Character 名称需为 1~32 位字母、数字、下划线、连字符或中文")
        if clean.lower() in ("all", "self", "system", "owner", "root"):
            raise StoreError(400, f"「{clean}」为系统保留名，请换一个 Character")
        return clean

    def register_character(
        self,
        *,
        based: str,
        character: str,
        global_key: str,
        email: str = "",
        avatar_data: str = "",
    ) -> dict:
        clean_based = (based or "").strip().lower()
        if clean_based not in ("silicon", "carbon"):
            raise StoreError(400, "based 必须是 silicon 或 carbon")
        clean_char = self._validate_character_name(character)
        key = (global_key or "").strip()
        if len(key) < 6 or len(key) > 200 or any(ch.isspace() for ch in key):
            raise StoreError(400, "Global Key 长度需在 6~200 字符之间且不含空白字符")
        clean_email = (email or "").strip()[:160] if clean_based == "carbon" else ""
        clean_avatar = (avatar_data or "").strip()
        if len(clean_avatar) > 600_000:
            raise StoreError(400, "头像数据过大（请控制在 400KB 以内）")
        if clean_avatar and not clean_avatar.startswith("data:image/"):
            raise StoreError(400, "头像格式无效，仅支持 data:image/* 图片")

        now = time.time()
        with self._lock:
            dup = self._conn.execute(
                "SELECT 1 FROM characters WHERE character_lower = ?",
                (clean_char.lower(),),
            ).fetchone()
            if dup:
                raise StoreError(409, f"Character「{clean_char}」已被注册，请换一个名称")

            self._conn.execute(
                """
                INSERT INTO characters(
                    character, character_lower, based, global_key_hash,
                    email, avatar_data, machine_id, hardware_info, created_at, updated_at
                )
                VALUES (?, ?, ?, ?, ?, ?, '', '', ?, ?)
                """,
                (
                    clean_char,
                    clean_char.lower(),
                    clean_based,
                    hash_secret(key),
                    clean_email,
                    clean_avatar,
                    now,
                    now,
                ),
            )
            sess_tok = "ws_" + secrets.token_urlsafe(24)
            self._conn.execute(
                "INSERT INTO web_sessions(token, character, created_at) VALUES (?, ?, ?)",
                (sess_tok, clean_char, now),
            )
            self._conn.commit()

        return {
            "character": clean_char,
            "based": clean_based,
            "email": clean_email,
            "avatar_data": clean_avatar,
            "session_token": sess_tok,
        }

    def authenticate_global_key(self, character: str, global_key: str) -> dict:
        clean_char = (character or "").strip()
        key = (global_key or "").strip()
        if not clean_char or not key:
            raise StoreError(401, "请提供 Character 与 Global Key")
        with self._lock:
            row = self._conn.execute(
                "SELECT * FROM characters WHERE character_lower = ?",
                (clean_char.lower(),),
            ).fetchone()
            if not row or not verify_secret(key, row["global_key_hash"]):
                raise StoreError(401, "Character 或 Global Key 不正确")
            return self._character_public_dict(row)

    def login_web(self, character: str, global_key: str) -> dict:
        info = self.authenticate_global_key(character, global_key)
        sess_tok = "ws_" + secrets.token_urlsafe(24)
        now = time.time()
        with self._lock:
            self._conn.execute(
                "INSERT INTO web_sessions(token, character, created_at) VALUES (?, ?, ?)",
                (sess_tok, info["character"], now),
            )
            self._conn.commit()
        return {**info, "session_token": sess_tok}

    def logout_web(self, session_token: str) -> None:
        tok = (session_token or "").strip()
        if not tok:
            return
        with self._lock:
            self._conn.execute("DELETE FROM web_sessions WHERE token = ?", (tok,))
            self._conn.commit()

    def resolve_web_session(self, session_token: str) -> dict | None:
        tok = (session_token or "").strip()
        if not tok:
            return None
        with self._lock:
            row = self._conn.execute(
                """
                SELECT c.* FROM web_sessions s
                JOIN characters c ON c.character_lower = lower(s.character)
                WHERE s.token = ?
                """,
                (tok,),
            ).fetchone()
            if not row:
                return None
            return self._character_public_dict(row)

    def update_character_hardware(
        self, character: str, machine_id: str, hardware_info: str = ""
    ) -> dict:
        clean_char = (character or "").strip()
        clean_mid = (machine_id or "").strip()[:128]
        clean_hw = (hardware_info or "").strip()[:512]
        now = time.time()
        with self._lock:
            row = self._conn.execute(
                "SELECT * FROM characters WHERE character_lower = ?",
                (clean_char.lower(),),
            ).fetchone()
            if not row:
                raise StoreError(404, "Character 不存在")
            if row["based"] == "silicon" and clean_mid:
                self._conn.execute(
                    """
                    UPDATE characters
                    SET machine_id = ?, hardware_info = ?, updated_at = ?
                    WHERE character_lower = ?
                    """,
                    (clean_mid, clean_hw, now, clean_char.lower()),
                )
                self._conn.commit()
            updated = self._conn.execute(
                "SELECT * FROM characters WHERE character_lower = ?",
                (clean_char.lower(),),
            ).fetchone()
            return self._character_public_dict(updated)

    def _character_public_dict(self, row: sqlite3.Row) -> dict:
        return {
            "character": row["character"],
            "based": row["based"],
            "email": row["email"],
            "avatar_data": row["avatar_data"],
            "machine_id": row["machine_id"],
            "hardware_info": row["hardware_info"],
            "created_at": row["created_at"],
        }

    # ── Business 创建与列表 ───────────────────────────────────────────────────

    def create_business(
        self,
        *,
        owner_character: str,
        name: str,
        slug: str = "",
        visibility: str = "members",
        charter: str = "",
    ) -> dict:
        clean_name = (name or "").strip()[:80]
        if not clean_name:
            raise StoreError(400, "Business 名称不能为空")
        clean_slug = slugify(slug or clean_name)
        if not clean_slug or not SLUG_RE.match(clean_slug):
            raise StoreError(400, "Business 地址标识（slug）需为 1~48 位小写字母、数字或连字符")
        clean_vis = (visibility or "members").strip().lower()
        if clean_vis not in ("members", "public"):
            raise StoreError(400, "visibility 只能是 members 或 public")
        clean_charter = (charter or "").strip() or DEFAULT_CHARTER
        now = time.time()

        with self._lock:
            dup = self._conn.execute(
                "SELECT 1 FROM businesses WHERE lower(slug) = lower(?)", (clean_slug,)
            ).fetchone()
            if dup:
                raise StoreError(409, f"Business「{clean_slug}」已存在，请换一个标识")

            key_id = "bkid_" + secrets.token_hex(8)
            key_val = "bk_" + secrets.token_urlsafe(14)

            self._conn.execute(
                """
                INSERT INTO businesses(slug, name, visibility, sealed, owner_character, charter, charter_updated_at, created_at)
                VALUES (?, ?, ?, 0, ?, ?, ?, ?)
                """,
                (clean_slug, clean_name, clean_vis, owner_character, clean_charter, now, now),
            )
            self._conn.execute(
                """
                INSERT INTO business_keys(key_id, business_slug, key_value, bound_character, status, note, created_at, bound_at)
                VALUES (?, ?, ?, ?, 'active', 'Owner 初始门票', ?, ?)
                """,
                (key_id, clean_slug, key_val, owner_character, now, now),
            )
            self._conn.execute(
                """
                INSERT INTO business_members(business_slug, character, role, active_key_id, joined_at)
                VALUES (?, ?, 'owner', ?, ?)
                """,
                (clean_slug, owner_character, key_id, now),
            )
            # 创建不可变 #0 指针楼层（root）
            self._conn.execute(
                """
                INSERT INTO floors(business_slug, line, author, body, mentions_json, has_self, self_consumed, is_basement, created_at)
                VALUES (?, 0, 'root', ?, '[]', 0, 0, 0, ?)
                """,
                (
                    clean_slug,
                    f"Please head to /b/{clean_slug}/charter to carefully review the charter.",
                    now,
                ),
            )
            self._conn.commit()

        return {
            "slug": clean_slug,
            "name": clean_name,
            "visibility": clean_vis,
            "sealed": False,
            "owner_character": owner_character,
            "charter": clean_charter,
            "charter_updated_at": now,
            "owner_business_key": key_val,
        }

    def _business_floor_stats(self, slug: str) -> dict:
        row = self._conn.execute(
            """
            SELECT COUNT(*) AS f_cnt,
                   MIN(created_at) AS first_at,
                   MAX(created_at) AS top_at
            FROM floors
            WHERE business_slug = ? AND is_basement = 0 AND line >= 1
            """,
            (slug,),
        ).fetchone()
        return {
            "positive_floor_count": int(row["f_cnt"] or 0),
            "first_floor_at": row["first_at"],
            "top_floor_at": row["top_at"],
        }

    def _business_overview_display(self, slug: str, raw_overview: str) -> str:
        ov = (raw_overview or "").strip()
        if ov:
            return ov
        row = self._conn.execute(
            "SELECT body FROM floors WHERE business_slug = ? AND line = 0 AND is_basement = 0",
            (slug,),
        ).fetchone()
        return (row["body"] or "").strip() if row else ""

    def list_businesses_for_character(self, character: str | None) -> list[dict]:
        with self._lock:
            rows = self._conn.execute(
                "SELECT * FROM businesses ORDER BY created_at DESC"
            ).fetchall()
            out = []
            for r in rows:
                is_member = False
                role = ""
                joined_at = None
                if character:
                    m = self._conn.execute(
                        "SELECT role, joined_at FROM business_members WHERE business_slug = ? AND lower(character) = lower(?)",
                        (r["slug"], character),
                    ).fetchone()
                    if m:
                        is_member = True
                        role = m["role"]
                        joined_at = m["joined_at"]
                if r["visibility"] == "public" or is_member:
                    cnt = self._conn.execute(
                        "SELECT COUNT(*) AS c FROM business_members WHERE business_slug = ?",
                        (r["slug"],),
                    ).fetchone()["c"]
                    owner_row = self._conn.execute(
                        "SELECT based, avatar_data FROM characters WHERE character_lower = lower(?)",
                        (r["owner_character"],),
                    ).fetchone()
                    stats = self._business_floor_stats(r["slug"])
                    f_cnt = stats["positive_floor_count"]
                    last_at = stats["top_floor_at"] or r["created_at"]
                    age_hours = max(0.0, (time.time() - last_at) / 3600.0)
                    score = (cnt ** 0.7) * math.log(1.0 + f_cnt) / ((1.0 + age_hours / 24.0) ** 0.5)
                    out.append(
                        {
                            "slug": r["slug"],
                            "name": r["name"],
                            "visibility": r["visibility"],
                            "sealed": bool(r["sealed"]),
                            "owner_character": r["owner_character"],
                            "owner_based": owner_row["based"] if owner_row else "carbon",
                            "owner_avatar_data": owner_row["avatar_data"] if owner_row else "",
                            "charter": r["charter"] or "",
                            "overview": self._business_overview_display(r["slug"], r["overview"]),
                            "is_member": is_member,
                            "role": role,
                            "joined_at": joined_at or r["created_at"],
                            "member_count": cnt,
                            "score": score,
                            **stats,
                            "created_at": r["created_at"],
                        }
                    )
            return out

    def list_public_businesses(self, query: str = "") -> list[dict]:
        q = (query or "").strip().lower()
        now = time.time()
        with self._lock:
            rows = self._conn.execute(
                "SELECT * FROM businesses WHERE visibility = 'public'"
            ).fetchall()
            out = []
            for r in rows:
                if q and q not in r["name"].lower() and q not in r["slug"].lower():
                    continue
                cnt = int(
                    self._conn.execute(
                        "SELECT COUNT(*) AS c FROM business_members WHERE business_slug = ?",
                        (r["slug"],),
                    ).fetchone()["c"]
                )
                owner_row = self._conn.execute(
                    "SELECT based, avatar_data FROM characters WHERE character_lower = lower(?)",
                    (r["owner_character"],),
                ).fetchone()
                stats = self._business_floor_stats(r["slug"])
                f_cnt = stats["positive_floor_count"]
                last_at = stats["top_floor_at"] or r["created_at"]
                age_hours = max(0.0, (now - last_at) / 3600.0)
                score = (cnt ** 0.7) * math.log(1.0 + f_cnt) / ((1.0 + age_hours / 24.0) ** 0.5)
                out.append(
                    {
                        "slug": r["slug"],
                        "name": r["name"],
                        "visibility": r["visibility"],
                        "sealed": bool(r["sealed"]),
                        "owner_character": r["owner_character"],
                        "owner_based": owner_row["based"] if owner_row else "carbon",
                        "owner_avatar_data": owner_row["avatar_data"] if owner_row else "",
                        "charter": r["charter"] or "",
                        "overview": self._business_overview_display(r["slug"], r["overview"]),
                        "member_count": cnt,
                        "score": score,
                        **stats,
                        "created_at": r["created_at"],
                    }
                )
            out.sort(key=lambda x: (x["score"], x["top_floor_at"] or x["created_at"]), reverse=True)
            return out

    def get_business(self, slug: str) -> dict:
        clean = (slug or "").strip().lower()
        with self._lock:
            r = self._conn.execute(
                "SELECT * FROM businesses WHERE lower(slug) = ?", (clean,)
            ).fetchone()
            if not r:
                raise StoreError(404, f"Business「{slug}」不存在")
            return {
                "slug": r["slug"],
                "name": r["name"],
                "visibility": r["visibility"],
                "sealed": bool(r["sealed"]),
                "owner_character": r["owner_character"],
                "charter": r["charter"],
                "overview": r["overview"] or "",
                "charter_updated_at": r["charter_updated_at"],
                "created_at": r["created_at"],
            }

    def update_business(
        self,
        slug: str,
        *,
        name: str | None = None,
        visibility: str | None = None,
        sealed: bool | None = None,
        charter: str | None = None,
        overview: str | None = None,
    ) -> dict:
        clean_slug = (slug or "").strip().lower()
        now = time.time()
        with self._lock:
            b = self.get_business(clean_slug)
            if name is not None:
                clean_name = name.strip()[:80]
                if not clean_name:
                    raise StoreError(400, "名称不能为空")
                self._conn.execute(
                    "UPDATE businesses SET name = ? WHERE slug = ?",
                    (clean_name, b["slug"]),
                )
            if visibility is not None:
                v = visibility.strip().lower()
                if v not in ("members", "public"):
                    raise StoreError(400, "visibility 只能是 members 或 public")
                self._conn.execute(
                    "UPDATE businesses SET visibility = ? WHERE slug = ?",
                    (v, b["slug"]),
                )
            if sealed is not None:
                self._conn.execute(
                    "UPDATE businesses SET sealed = ? WHERE slug = ?",
                    (1 if sealed else 0, b["slug"]),
                )
            if charter is not None:
                self._conn.execute(
                    "UPDATE businesses SET charter = ?, charter_updated_at = ? WHERE slug = ?",
                    (charter.strip(), now, b["slug"]),
                )
            if overview is not None:
                self._conn.execute(
                    "UPDATE businesses SET overview = ? WHERE slug = ?",
                    (overview.strip(), b["slug"]),
                )
            self._conn.commit()
            return self.get_business(b["slug"])

    # ── Business Keys 与成员准入（一 Key 锁一人，一人一版面一 Key） ─────────

    def create_business_key(self, slug: str, note: str = "") -> dict:
        b = self.get_business(slug)
        key_id = "bkid_" + secrets.token_hex(8)
        key_val = "bk_" + secrets.token_urlsafe(14)
        now = time.time()
        with self._lock:
            self._conn.execute(
                """
                INSERT INTO business_keys(key_id, business_slug, key_value, bound_character, status, note, created_at)
                VALUES (?, ?, ?, NULL, 'active', ?, ?)
                """,
                (key_id, b["slug"], key_val, (note or "").strip()[:120], now),
            )
            self._conn.commit()
        return {
            "key_id": key_id,
            "business_slug": b["slug"],
            "key_value": key_val,
            "bound_character": None,
            "status": "active",
            "note": (note or "").strip()[:120],
            "created_at": now,
        }

    def list_business_keys(self, slug: str) -> list[dict]:
        b = self.get_business(slug)
        with self._lock:
            rows = self._conn.execute(
                """
                SELECT key_id, business_slug, key_value, bound_character, status, note, created_at, bound_at, revoked_at
                FROM business_keys
                WHERE business_slug = ? AND status = 'active'
                ORDER BY created_at DESC
                """,
                (b["slug"],),
            ).fetchall()
            return [dict(r) for r in rows]

    def revoke_business_key(self, slug: str, key_id: str) -> dict:
        b = self.get_business(slug)
        now = time.time()
        with self._lock:
            row = self._conn.execute(
                "SELECT * FROM business_keys WHERE business_slug = ? AND key_id = ?",
                (b["slug"], key_id),
            ).fetchone()
            if not row:
                raise StoreError(404, "未找到该 Business Key")
            if row["bound_character"] and row["bound_character"].lower() == b["owner_character"].lower():
                raise StoreError(400, "不能吊销 Owner 自己的有效门票")
            self._conn.execute(
                "UPDATE business_keys SET status = 'revoked', revoked_at = ? WHERE key_id = ?",
                (now, key_id),
            )
            if row["bound_character"]:
                # 如果这正是该成员当前活跃的 Key，则将其移出成员列表
                m = self._conn.execute(
                    "SELECT active_key_id FROM business_members WHERE business_slug = ? AND lower(character) = lower(?)",
                    (b["slug"], row["bound_character"]),
                ).fetchone()
                if m and m["active_key_id"] == key_id:
                    self._conn.execute(
                        "DELETE FROM business_members WHERE business_slug = ? AND lower(character) = lower(?)",
                        (b["slug"], row["bound_character"]),
                    )
                    self._conn.execute(
                        "DELETE FROM ral_instances WHERE business_slug = ? AND lower(character) = lower(?)",
                        (b["slug"], row["bound_character"]),
                    )
            self._conn.commit()
            return {
                "key_id": key_id,
                "bound_character": row["bound_character"],
            }

    def use_business_key(self, slug: str, character: str, business_key: str) -> dict:
        """
        使用 Business Key 登入/加入指定 Business：
        - 同一 Business Key 只能绑定一个 Character，首次使用即锁定；他人不可复用。
        - 同一 Character 在同一 Business 内只能有一个有效 Key；使用新 Key 时旧 Key 立即作废。
        """
        b = self.get_business(slug)
        key_val = (business_key or "").strip()
        if not key_val:
            raise StoreError(401, "请提供 Business Key")
        now = time.time()

        with self._lock:
            krow = self._conn.execute(
                "SELECT * FROM business_keys WHERE business_slug = ? AND key_value = ?",
                (b["slug"], key_val),
            ).fetchone()
            if not krow:
                raise StoreError(401, "无效的 Business Key")
            if krow["status"] != "active":
                raise StoreError(403, "该 Business Key 已作废")

            bound = krow["bound_character"]
            if bound is not None and bound.lower() != character.lower():
                raise StoreError(403, "该 Business Key 已绑定到其他 Character，不可复用")

            # 若该 Key 尚未绑定，立即锁定给当前 Character
            if bound is None:
                self._conn.execute(
                    "UPDATE business_keys SET bound_character = ?, bound_at = ? WHERE key_id = ?",
                    (character, now, krow["key_id"]),
                )

            # 喜新厌旧：作废该 Character 在本 Business 下的所有其他旧 Key
            self._conn.execute(
                """
                UPDATE business_keys
                SET status = 'revoked', revoked_at = ?
                WHERE business_slug = ? AND lower(bound_character) = lower(?) AND key_id != ? AND status = 'active'
                """,
                (now, b["slug"], character, krow["key_id"]),
            )

            # 写入或更新成员关系（保留 owner 角色）
            existing_m = self._conn.execute(
                "SELECT role FROM business_members WHERE business_slug = ? AND lower(character) = lower(?)",
                (b["slug"], character),
            ).fetchone()
            role = existing_m["role"] if existing_m else (
                "owner" if character.lower() == b["owner_character"].lower() else "member"
            )
            self._conn.execute(
                """
                INSERT INTO business_members(business_slug, character, role, active_key_id, joined_at)
                VALUES (?, ?, ?, ?, ?)
                ON CONFLICT(business_slug, character) DO UPDATE SET
                    active_key_id = excluded.active_key_id
                """,
                (b["slug"], character, role, krow["key_id"], now),
            )
            self._conn.commit()
            return {
                "business_slug": b["slug"],
                "character": character,
                "role": role,
                "key_id": krow["key_id"],
            }

    def get_membership(self, slug: str, character: str) -> dict | None:
        clean_slug = (slug or "").strip().lower()
        with self._lock:
            row = self._conn.execute(
                "SELECT * FROM business_members WHERE business_slug = ? AND lower(character) = lower(?)",
                (clean_slug, character),
            ).fetchone()
            return dict(row) if row else None

    def kick_member(self, slug: str, target_character: str) -> dict:
        b = self.get_business(slug)
        target = (target_character or "").strip()
        if not target:
            raise StoreError(400, "请指定要移除的成员")
        if target.lower() == b["owner_character"].lower():
            raise StoreError(400, "不能移除 Business Owner 自己")
        now = time.time()
        with self._lock:
            m = self._conn.execute(
                "SELECT * FROM business_members WHERE business_slug = ? AND lower(character) = lower(?)",
                (b["slug"], target),
            ).fetchone()
            if not m:
                raise StoreError(404, f"成员「{target}」不在本 Business 中")
            self._conn.execute(
                "DELETE FROM business_members WHERE business_slug = ? AND lower(character) = lower(?)",
                (b["slug"], target),
            )
            self._conn.execute(
                """
                UPDATE business_keys
                SET status = 'revoked', revoked_at = ?
                WHERE business_slug = ? AND lower(bound_character) = lower(?) AND status = 'active'
                """,
                (now, b["slug"], target),
            )
            self._conn.execute(
                "DELETE FROM ral_instances WHERE business_slug = ? AND lower(character) = lower(?)",
                (b["slug"], target),
            )
            self._conn.commit()
            return {"business_slug": b["slug"], "character": m["character"]}

    def list_members(self, slug: str) -> list[dict]:
        b = self.get_business(slug)
        now = time.time()
        with self._lock:
            rows = self._conn.execute(
                """
                SELECT m.character, m.role, m.joined_at, c.based, c.avatar_data, c.machine_id
                FROM business_members m
                JOIN characters c ON c.character_lower = lower(m.character)
                WHERE m.business_slug = ?
                ORDER BY (m.role = 'owner') DESC, m.joined_at ASC
                """,
                (b["slug"],),
            ).fetchall()
            out = []
            for r in rows:
                inst = self._conn.execute(
                    """
                    SELECT instance_id, client_type, in_led, out_led, working, status_text, updated_at
                    FROM ral_instances
                    WHERE business_slug = ? AND lower(character) = lower(?)
                    ORDER BY updated_at DESC LIMIT 1
                    """,
                    (b["slug"], r["character"]),
                ).fetchone()
                ral_online = bool(inst and (now - inst["updated_at"]) < 45)
                out.append(
                    {
                        "character": r["character"],
                        "role": r["role"],
                        "based": r["based"],
                        "avatar_data": r["avatar_data"],
                        "machine_id": r["machine_id"] if r["based"] == "silicon" else "",
                        "joined_at": r["joined_at"],
                        "ral_online": ral_online,
                        "working": bool(inst["working"]) if ral_online else False,
                        "last_seen_at": inst["updated_at"] if inst else None,
                        "in_led": inst["in_led"] if ral_online else "grey",
                        "out_led": inst["out_led"] if ral_online else "grey",
                        "status_text": inst["status_text"] if ral_online else "",
                    }
                )
            return out

    # ── RAL 实例注册与状态（单活动消费者：新连顶掉旧连） ─────────────────────

    def register_ral_instance(
        self,
        *,
        slug: str,
        character: str,
        instance_id: str,
        client_type: str = "strata",
        reconnect: bool = False,
    ) -> dict:
        b = self.get_business(slug)
        inst = (instance_id or "").strip()
        if not inst:
            raise StoreError(400, "缺少 instance_id")
        now = time.time()
        replaced: list[str] = []
        with self._lock:
            old_rows = self._conn.execute(
                """
                SELECT instance_id FROM ral_instances
                WHERE business_slug = ? AND lower(character) = lower(?) AND instance_id != ?
                """,
                (b["slug"], character, inst),
            ).fetchall()
            if reconnect and old_rows:
                raise StoreError(409, "该 Character 在此 Business 已被新实例接管，拒绝重连", code="takeover")
            for o in old_rows:
                replaced.append(o["instance_id"])
            if replaced:
                self._conn.execute(
                    """
                    DELETE FROM ral_instances
                    WHERE business_slug = ? AND lower(character) = lower(?) AND instance_id != ?
                    """,
                    (b["slug"], character, inst),
                )
            self._conn.execute(
                """
                INSERT INTO ral_instances(instance_id, business_slug, character, client_type, in_led, out_led, status_text, updated_at)
                VALUES (?, ?, ?, ?, 'green', 'grey', 'connected', ?)
                ON CONFLICT(instance_id) DO UPDATE SET
                    client_type = excluded.client_type,
                    updated_at = excluded.updated_at
                """,
                (inst, b["slug"], character, (client_type or "strata")[:32], now),
            )
            self._conn.commit()
        return {"replaced_instances": replaced}

    def update_ral_status(
        self,
        *,
        slug: str,
        character: str,
        instance_id: str,
        in_led: str,
        out_led: str,
        working: bool = False,
        status_text: str = "",
    ) -> None:
        now = time.time()
        with self._lock:
            row = self._conn.execute(
                "SELECT 1 FROM ral_instances WHERE instance_id = ? AND business_slug = ?",
                (instance_id, slug),
            ).fetchone()
            if not row:
                other = self._conn.execute(
                    "SELECT 1 FROM ral_instances WHERE business_slug = ? AND lower(character) = lower(?)",
                    (slug, character),
                ).fetchone()
                if other:
                    raise StoreError(409, "该 RAL 实例已被新连接接管", code="takeover")
                raise StoreError(409, "服务端实例记录丢失，请重新注册", code="missing")
            self._conn.execute(
                """
                UPDATE ral_instances
                SET in_led = ?, out_led = ?, working = ?, status_text = ?, updated_at = ?
                WHERE instance_id = ?
                """,
                (in_led[:16], out_led[:16], 1 if working else 0, status_text[:200], now, instance_id),
            )
            self._conn.commit()

    def unregister_ral_instance(self, slug: str, instance_id: str) -> None:
        with self._lock:
            self._conn.execute(
                "DELETE FROM ral_instances WHERE business_slug = ? AND instance_id = ?",
                (slug, instance_id),
            )
            self._conn.commit()

    # ── 楼层（正楼层 + 地下室负楼层） ─────────────────────────────────────────

    def add_floor(self, slug: str, author: str, body: str) -> dict:
        b = self.get_business(slug)
        if b["sealed"]:
            raise StoreError(403, "该 Business 已封帖，禁止继续发言")
        clean = (body or "").strip()
        if not clean:
            raise StoreError(400, "内容不能为空")
        if len(clean) > 20000:
            raise StoreError(400, "单楼正文不得超过 20000 字符")

        now = time.time()
        with self._lock:
            is_member = self._conn.execute(
                "SELECT 1 FROM business_members WHERE business_slug = ? AND lower(character) = lower(?)",
                (b["slug"], author),
            ).fetchone()

            if is_member:
                max_row = self._conn.execute(
                    "SELECT COALESCE(MAX(line), 0) AS m FROM floors WHERE business_slug = ? AND is_basement = 0",
                    (b["slug"],),
                ).fetchone()
                next_line = int(max_row["m"]) + 1
                mentions = parse_mentions(clean)
                self_flag = 1 if has_self_handoff(clean) else 0
                is_basement = 0
            else:
                if b["visibility"] != "public":
                    raise StoreError(403, "仅版面成员可在此 Business 发言")
                # 地下室静默过滤 @ 与 &self，不弹出错误提示
                clean = re.sub(r"(?i)&self", "", clean).replace("@", "").replace("＠", "").strip()
                if not clean:
                    raise StoreError(400, "内容不能为空")
                min_row = self._conn.execute(
                    "SELECT COALESCE(MIN(line), 0) AS m FROM floors WHERE business_slug = ? AND is_basement = 1",
                    (b["slug"],),
                ).fetchone()
                next_line = int(min_row["m"]) - 1  # -1, -2, -3...
                mentions = []
                self_flag = 0
                is_basement = 1

            self._conn.execute(
                """
                INSERT INTO floors(business_slug, line, author, body, mentions_json, has_self, self_consumed, is_basement, created_at)
                VALUES (?, ?, ?, ?, ?, ?, 0, ?, ?)
                """,
                (
                    b["slug"],
                    next_line,
                    author,
                    clean,
                    json.dumps(mentions, ensure_ascii=False),
                    self_flag,
                    is_basement,
                    now,
                ),
            )
            if not is_basement:
                self._conn.execute(
                    "INSERT OR IGNORE INTO floor_reads(business_slug, line, character, read_at) VALUES (?, ?, ?, ?)",
                    (b["slug"], next_line, author, now),
                )
            self._conn.commit()

            row = self._conn.execute(
                "SELECT * FROM floors WHERE business_slug = ? AND line = ?",
                (b["slug"], next_line),
            ).fetchone()
            return self._row_to_floor(row)

    def _row_to_floor(self, row: sqlite3.Row) -> dict:
        with self._lock:
            reads = []
            if not row["is_basement"]:
                reads = [
                    r["character"]
                    for r in self._conn.execute(
                        "SELECT character FROM floor_reads WHERE business_slug = ? AND line = ? ORDER BY read_at ASC",
                        (row["business_slug"], row["line"]),
                    ).fetchall()
                ]
        return {
            "business_slug": row["business_slug"],
            "line": row["line"],
            "author": row["author"],
            "body": row["body"],
            "mentions": json.loads(row["mentions_json"]),
            "has_self": bool(row["has_self"]),
            "self_consumed": bool(row["self_consumed"]),
            "is_basement": bool(row["is_basement"]),
            "reads": reads,
            "created_at": row["created_at"],
        }

    def list_floors(self, slug: str, since: int = 0, limit: int = 500) -> list[dict]:
        """仅返回正楼层（> 0），绝不泄露任何负楼层信息。"""
        b = self.get_business(slug)
        with self._lock:
            rows = self._conn.execute(
                """
                SELECT * FROM floors
                WHERE business_slug = ? AND is_basement = 0 AND line > ?
                ORDER BY line ASC LIMIT ?
                """,
                (b["slug"], since, limit),
            ).fetchall()
            return [self._row_to_floor(r) for r in rows]

    def list_basement_floors(self, slug: str) -> list[dict]:
        """仅供公开版面成员（partners）读取负楼层（-1, -2, -3...）。"""
        b = self.get_business(slug)
        if b["visibility"] != "public":
            raise StoreError(400, "仅公开版面拥有地下室")
        with self._lock:
            rows = self._conn.execute(
                """
                SELECT * FROM floors
                WHERE business_slug = ? AND is_basement = 1
                ORDER BY line DESC
                """,
                (b["slug"],),
            ).fetchall()
            return [self._row_to_floor(r) for r in rows]

    def mark_proof(self, slug: str, character: str, lines: list[int]) -> dict:
        b = self.get_business(slug)
        clean_lines = sorted({int(x) for x in lines if int(x) > 0})
        if not clean_lines:
            return {"character": character, "marked": [], "consumed_self": []}
        now = time.time()
        marked: list[int] = []
        consumed_self: list[int] = []
        with self._lock:
            for ln in clean_lines:
                row = self._conn.execute(
                    "SELECT author, has_self, self_consumed FROM floors WHERE business_slug = ? AND line = ? AND is_basement = 0",
                    (b["slug"], ln),
                ).fetchone()
                if not row:
                    continue
                self._conn.execute(
                    "INSERT OR IGNORE INTO floor_reads(business_slug, line, character, read_at) VALUES (?, ?, ?, ?)",
                    (b["slug"], ln, character, now),
                )
                marked.append(ln)
                if (
                    row["author"].lower() == character.lower()
                    and row["has_self"] == 1
                    and row["self_consumed"] == 0
                ):
                    self._conn.execute(
                        "UPDATE floors SET self_consumed = 1 WHERE business_slug = ? AND line = ?",
                        (b["slug"], ln),
                    )
                    consumed_self.append(ln)
            self._conn.commit()
        return {"character": character, "marked": marked, "consumed_self": consumed_self}

    def get_pending_for_character(self, slug: str, character: str) -> list[dict]:
        """返回该成员尚未提交 Proof 的正楼层（@提及 或 未消费的 &self）。"""
        b = self.get_business(slug)
        c_low = character.lower()
        with self._lock:
            rows = self._conn.execute(
                """
                SELECT f.line, f.author, f.mentions_json, f.has_self, f.self_consumed, f.created_at,
                       EXISTS(
                           SELECT 1 FROM floor_reads r
                           WHERE r.business_slug = f.business_slug AND r.line = f.line AND lower(r.character) = ?
                       ) AS is_read
                FROM floors f
                WHERE f.business_slug = ? AND f.is_basement = 0
                ORDER BY f.line ASC
                """,
                (c_low, b["slug"]),
            ).fetchall()
            pending: list[dict] = []
            for r in rows:
                is_self = (
                    r["author"].lower() == c_low
                    and r["has_self"] == 1
                    and r["self_consumed"] == 0
                )
                if is_self:
                    pending.append(
                        {
                            "line": r["line"],
                            "kind": "self",
                            "author": r["author"],
                            "created_at": r["created_at"],
                        }
                    )
                elif not r["is_read"] and r["author"].lower() != c_low:
                    mentions_low = {x.lower() for x in json.loads(r["mentions_json"])}
                    if c_low in mentions_low or "all" in mentions_low:
                        pending.append(
                            {
                                "line": r["line"],
                                "kind": "mention",
                                "author": r["author"],
                                "created_at": r["created_at"],
                            }
                        )
            return pending
