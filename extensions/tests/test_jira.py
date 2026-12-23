#!/usr/bin/env python3
"""Unit and local mock-server E2E test suite for the official Jira YCP v1.0 connector."""

from __future__ import annotations

import asyncio
import base64
import copy
import importlib.util
import json
import os
import re
import subprocess
import sys
import threading
import unittest
import urllib.parse
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple
from unittest.mock import AsyncMock, patch

ROOT = Path(__file__).resolve().parents[1]
JIRA_DIR = ROOT / "connectors" / "jira"
SDK_DIR = ROOT / "sdks" / "python"
if str(SDK_DIR) not in sys.path:
    sys.path.insert(0, str(SDK_DIR))

from yi_connector import OutboxError  # noqa: E402


def _load_jira_module():
    spec = importlib.util.spec_from_file_location("jira_connector_main", JIRA_DIR / "main.py")
    assert spec and spec.loader
    mod = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = mod
    spec.loader.exec_module(mod)
    return mod


jira_mod = _load_jira_module()


def _adf_doc(*blocks: Dict[str, Any]) -> Dict[str, Any]:
    return {"type": "doc", "version": 1, "content": list(blocks)}


def _adf_para(text: str) -> Dict[str, Any]:
    return {"type": "paragraph", "content": [{"type": "text", "text": text}]}


class MockJiraState:
    """In-memory Jira Cloud (v3) and Jira Server/DC (v2) backend for local HTTP E2E tests."""

    def __init__(self, *, mode: str = "cloud", sub_path: str = "", page_size: int = 2) -> None:
        self.mode = mode  # "cloud" or "server"
        self.sub_path = sub_path.rstrip("/")
        self.page_size = page_size
        self.expected_email = "bot@example.com"
        self.expected_token = "cloud-secret-token" if mode == "cloud" else "server-pat-secret"
        self.myself: Dict[str, Any] = (
            {
                "accountId": "acc-self-001",
                "displayName": "Cloud Bot",
                "emailAddress": "bot@example.com",
            }
            if mode == "cloud"
            else {
                "name": "srv-bot",
                "key": "JIRAUSER1001",
                "displayName": "Server Admin",
                "emailAddress": "srv-bot@corp.local",
            }
        )
        self.issues: Dict[str, Dict[str, Any]] = {}
        self.issue_order: List[str] = []
        self.transitions: Dict[str, List[Dict[str, Any]]] = {}
        self.next_comment_id = 1000
        self.legacy_search_hits = 0
        self.search_requests: List[Dict[str, Any]] = []
        self.comment_posts: List[Tuple[str, Any]] = []
        self.update_puts: List[Tuple[str, Dict[str, Any]]] = []
        self.redirect_target_hits = 0
        # Optional search comment shaping to simulate Jira truncation / omitted comment fields
        self.search_inline_comment_limit: Optional[int] = None
        self.omit_search_comments: bool = False
        # Inject raw non-JSON 200 response or HTTP error overrides
        self.forced_status: Optional[Tuple[int, Dict[str, str], str]] = None
        self.forced_raw_200: Optional[bytes] = None

    def add_issue(
        self,
        key: str,
        *,
        summary: str,
        status: str = "Open",
        priority: str = "Medium",
        issue_type: str = "Task",
        assignee: Optional[Dict[str, Any]] = None,
        reporter: Optional[Dict[str, Any]] = None,
        description: Any = None,
        updated: str = "2026-12-22T01:00:00.000+0000",
        created: str = "2026-12-22T00:00:00.000+0000",
        labels: Optional[List[str]] = None,
        comments: Optional[List[Dict[str, Any]]] = None,
    ) -> None:
        proj_key = key.split("-", 1)[0]
        if description is None:
            description = _adf_doc(_adf_para(f"Description for {key}")) if self.mode == "cloud" else f"Description for {key}"
        c_list = list(comments or [])
        self.issues[key] = {
            "id": str(10000 + len(self.issues)),
            "key": key,
            "fields": {
                "summary": summary,
                "status": {"name": status},
                "priority": {"name": priority},
                "issuetype": {"name": issue_type},
                "project": {"key": proj_key, "name": f"Project {proj_key}"},
                "assignee": assignee,
                "reporter": reporter or {"accountId": "acc-rep", "name": "reporter", "displayName": "Reporter"},
                "description": description,
                "labels": list(labels or []),
                "created": created,
                "updated": updated,
                "comment": {
                    "startAt": 0,
                    "maxResults": len(c_list),
                    "total": len(c_list),
                    "comments": c_list,
                },
            },
        }
        if key not in self.issue_order:
            self.issue_order.append(key)
        self.transitions.setdefault(
            key,
            [
                {"id": "11", "name": "Start Progress", "to": {"name": "In Progress"}},
                {"id": "21", "name": "Resolve Issue", "to": {"name": "Done"}},
            ],
        )

    def append_comment(
        self,
        key: str,
        *,
        body: Any,
        author: Dict[str, Any],
        created: str = "2026-12-22T02:00:00.000+0000",
    ) -> str:
        self.next_comment_id += 1
        cid = str(self.next_comment_id)
        issue = self.issues[key]
        c_obj = {"id": cid, "author": author, "body": body, "created": created, "updated": created}
        comments = issue["fields"]["comment"]["comments"]
        comments.append(c_obj)
        issue["fields"]["comment"]["total"] = len(comments)
        issue["fields"]["comment"]["maxResults"] = len(comments)
        issue["fields"]["updated"] = created
        return cid

    def check_auth(self, auth_header: Optional[str]) -> bool:
        if not auth_header:
            return False
        if self.mode == "cloud":
            expected = "Basic " + base64.b64encode(
                f"{self.expected_email}:{self.expected_token}".encode("utf-8")
            ).decode("ascii")
            return auth_header == expected
        return auth_header == f"Bearer {self.expected_token}"


class MockJiraServer:
    """Context-managed local HTTP server simulating Jira Cloud v3 or Jira Server/DC v2."""

    def __init__(self, state: MockJiraState) -> None:
        self.state = state
        self._httpd: Optional[ThreadingHTTPServer] = None
        self._thread: Optional[threading.Thread] = None
        self.base_url: str = ""

    def __enter__(self) -> "MockJiraServer":
        state = self.state

        class _Handler(BaseHTTPRequestHandler):
            def log_message(self, fmt: str, *args: Any) -> None:
                return

            def _send_json(self, code: int, payload: Any, extra_headers: Optional[Dict[str, str]] = None) -> None:
                raw = json.dumps(payload).encode("utf-8")
                self.send_response(code)
                self.send_header("Content-Type", "application/json; charset=utf-8")
                self.send_header("Content-Length", str(len(raw)))
                for k, v in (extra_headers or {}).items():
                    self.send_header(k, v)
                self.end_headers()
                self.wfile.write(raw)

            def _read_json(self) -> Dict[str, Any]:
                length = int(self.headers.get("Content-Length") or 0)
                raw = self.rfile.read(length) if length > 0 else b"{}"
                return json.loads(raw.decode("utf-8"))

            def _strip_prefix(self, raw_path: str) -> Optional[Tuple[str, Dict[str, List[str]]]]:
                parsed = urllib.parse.urlsplit(raw_path)
                path = parsed.path
                if state.sub_path:
                    if not path.startswith(state.sub_path + "/"):
                        return None
                    path = path[len(state.sub_path) :]
                return path, urllib.parse.parse_qs(parsed.query)

            def _handle_common(self, method: str) -> None:
                parsed = urllib.parse.urlsplit(self.path)
                if parsed.path == "/redirect-target":
                    state.redirect_target_hits += 1
                    self._send_json(200, {"leaked": True})
                    return

                if state.forced_raw_200 is not None:
                    raw_body = state.forced_raw_200
                    self.send_response(200)
                    self.send_header("Content-Type", "text/html; charset=utf-8")
                    self.send_header("Content-Length", str(len(raw_body)))
                    self.end_headers()
                    self.wfile.write(raw_body)
                    return

                if state.forced_status is not None:
                    code, hdrs, msg = state.forced_status
                    if 300 <= code < 400:
                        self.send_response(code)
                        for k, v in hdrs.items():
                            self.send_header(k, v)
                        self.end_headers()
                        return
                    self._send_json(code, {"errorMessages": [msg]}, extra_headers=hdrs)
                    return

                stripped = self._strip_prefix(self.path)
                if stripped is None:
                    self._send_json(404, {"errorMessages": ["Wrong sub-path"]})
                    return
                path, qs = stripped

                if not state.check_auth(self.headers.get("Authorization")):
                    self._send_json(401, {"errorMessages": ["Unauthorized"]})
                    return

                api_prefix = "/rest/api/3" if state.mode == "cloud" else "/rest/api/2"

                # Explicitly enforce CHANGE-2046 on Cloud: legacy /rest/api/3/search -> 410 Gone
                if state.mode == "cloud" and path == "/rest/api/3/search":
                    state.legacy_search_hits += 1
                    self._send_json(
                        410,
                        {"errorMessages": ["The requested API has been removed. Use /rest/api/3/search/jql instead."]},
                    )
                    return

                if not path.startswith(api_prefix):
                    self._send_json(404, {"errorMessages": [f"Unknown API version path: {path}"]})
                    return
                rel = path[len(api_prefix) :]

                if method == "GET" and rel == "/myself":
                    self._send_json(200, state.myself)
                    return

                # Cloud v3 search/jql
                if state.mode == "cloud" and method == "POST" and rel == "/search/jql":
                    body = self._read_json()
                    state.search_requests.append(body)
                    if "startAt" in body:
                        self._send_json(400, {"errorMessages": ["startAt is not supported on /rest/api/3/search/jql"]})
                        return
                    fields_req = body.get("fields")
                    if not isinstance(fields_req, list) or not fields_req:
                        self._send_json(400, {"errorMessages": ["fields must be explicitly requested on /search/jql"]})
                        return
                    token = body.get("nextPageToken")
                    offset = int(token.split(":", 1)[1]) if isinstance(token, str) and token.startswith("page:") else 0
                    req_max = int(body.get("maxResults") or state.page_size)
                    eff_page = min(state.page_size, max(1, req_max))
                    all_issues = [copy.deepcopy(state.issues[k]) for k in state.issue_order if k in state.issues]
                    for item in all_issues:
                        if state.omit_search_comments:
                            item["fields"]["comment"] = None
                        elif state.search_inline_comment_limit is not None:
                            c_obj = item["fields"].get("comment")
                            if isinstance(c_obj, dict) and isinstance(c_obj.get("comments"), list):
                                lim = state.search_inline_comment_limit
                                c_obj["comments"] = c_obj["comments"][:lim]
                                c_obj["maxResults"] = lim
                    sliced = all_issues[offset : offset + eff_page]
                    next_off = offset + len(sliced)
                    is_last = next_off >= len(all_issues)
                    resp: Dict[str, Any] = {"issues": sliced, "isLast": is_last}
                    if not is_last:
                        resp["nextPageToken"] = f"page:{next_off}"
                    self._send_json(200, resp)
                    return

                # Server v2 search
                if state.mode == "server" and method == "POST" and rel == "/search":
                    body = self._read_json()
                    state.search_requests.append(body)
                    start_at = int(body.get("startAt") or 0)
                    req_max = int(body.get("maxResults") or state.page_size)
                    eff_page = min(state.page_size, max(1, req_max))
                    all_issues = [copy.deepcopy(state.issues[k]) for k in state.issue_order if k in state.issues]
                    sliced = all_issues[start_at : start_at + eff_page]
                    self._send_json(
                        200,
                        {
                            "startAt": start_at,
                            "maxResults": eff_page,
                            "total": len(all_issues),
                            "issues": sliced,
                        },
                    )
                    return

                # Issue sub-routes: /issue/{key}[/comment | /transitions]
                m_issue = re.fullmatch(r"/issue/([^/]+)(/.*)?", rel)
                if m_issue:
                    key = urllib.parse.unquote(m_issue.group(1))
                    sub = m_issue.group(2) or ""
                    issue = state.issues.get(key)
                    if issue is None:
                        self._send_json(404, {"errorMessages": [f"Issue Does Not Exist: {key}"]})
                        return

                    if method == "GET" and sub == "":
                        self._send_json(200, copy.deepcopy(issue))
                        return

                    if method == "PUT" and sub == "":
                        body = self._read_json()
                        upd_fields = body.get("fields") or {}
                        state.update_puts.append((key, upd_fields))
                        for fk, fv in upd_fields.items():
                            issue["fields"][fk] = fv
                        self.send_response(204)
                        self.end_headers()
                        return

                    if method == "GET" and sub == "/comment":
                        start_at = int((qs.get("startAt") or ["0"])[0])
                        max_res = int((qs.get("maxResults") or ["20"])[0])
                        all_c = issue["fields"]["comment"]["comments"]
                        sliced = all_c[start_at : start_at + max_res]
                        self._send_json(
                            200,
                            {
                                "startAt": start_at,
                                "maxResults": max_res,
                                "total": len(all_c),
                                "comments": copy.deepcopy(sliced),
                            },
                        )
                        return

                    if method == "POST" and sub == "/comment":
                        body = self._read_json()
                        c_body = body.get("body")
                        if state.mode == "cloud":
                            if not isinstance(c_body, dict) or c_body.get("type") != "doc" or c_body.get("version") != 1:
                                self._send_json(400, {"errorMessages": ["Cloud v3 comment body must be valid ADF v1 doc"]})
                                return
                        else:
                            if not isinstance(c_body, str):
                                self._send_json(400, {"errorMessages": ["Server v2 comment body must be a plain string"]})
                                return
                        state.comment_posts.append((key, c_body))
                        cid = state.append_comment(key, body=c_body, author=state.myself)
                        self._send_json(201, {"id": cid, "body": c_body, "author": state.myself})
                        return

                    if method == "GET" and sub == "/transitions":
                        self._send_json(200, {"transitions": copy.deepcopy(state.transitions.get(key, []))})
                        return

                    if method == "POST" and sub == "/transitions":
                        body = self._read_json()
                        tid = str((body.get("transition") or {}).get("id") or "")
                        matched = next((t for t in state.transitions.get(key, []) if str(t.get("id")) == tid), None)
                        if matched is None:
                            self._send_json(400, {"errorMessages": [f"Invalid transition id: {tid}"]})
                            return
                        issue["fields"]["status"] = {"name": matched["to"]["name"]}
                        self.send_response(204)
                        self.end_headers()
                        return

                self._send_json(404, {"errorMessages": [f"Route not found: {method} {path}"]})

            def do_GET(self) -> None:
                self._handle_common("GET")

            def do_POST(self) -> None:
                self._handle_common("POST")

            def do_PUT(self) -> None:
                self._handle_common("PUT")

        self._httpd = ThreadingHTTPServer(("127.0.0.1", 0), _Handler)
        self._thread = threading.Thread(target=self._httpd.serve_forever, daemon=True)
        self._thread.start()
        port = self._httpd.server_address[1]
        self.base_url = f"http://127.0.0.1:{port}{state.sub_path}"
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        if self._httpd is not None:
            self._httpd.shutdown()
            self._httpd.server_close()


# ---------- Tests ----------


class TestManifestAndStaticGuards(unittest.TestCase):
    def test_manifest_contract_and_advanced_fields(self) -> None:
        manifest = json.loads((JIRA_DIR / "manifest.json").read_text(encoding="utf-8"))
        self.assertEqual(manifest["id"], "jira")
        self.assertEqual(manifest["name"], "Jira")
        self.assertEqual(manifest["version"], "1.0.0")
        self.assertEqual(manifest["category"], "productivity")
        self.assertEqual(manifest["icon"], "jira")
        self.assertEqual(manifest["group"], "jira")
        self.assertEqual(manifest["groupName"], "Jira")
        self.assertEqual(manifest["language"], "python")
        self.assertEqual(manifest["command"], ["python3", "main.py"])
        self.assertEqual(manifest["capabilities"], ["inbox", "outbox", "mcp", "resources.context"])

        setup = manifest["setup"]
        self.assertEqual(setup["authType"], "credentials")
        self.assertTrue(setup["recommended"])
        self.assertEqual(setup["docsUrl"], "https://id.atlassian.com/manage-profile/security/api-tokens")
        self.assertEqual(len(setup["steps"]), 3)

        schema = manifest["configSchema"]
        self.assertEqual(schema["required"], ["baseUrl", "authMode", "apiToken"])
        props = schema["properties"]
        self.assertEqual(props["authMode"]["enum"], ["cloud_basic", "server_pat"])
        self.assertEqual(props["authMode"]["default"], "cloud_basic")
        self.assertTrue(props["apiToken"].get("x-secret"))
        self.assertFalse(props["email"].get("x-advanced", False))
        self.assertFalse(props["projects"].get("x-advanced", False))
        for adv_key in ("jql", "watchComments", "pollIntervalSec", "maxIssuesPerPoll", "caBundlePath"):
            self.assertTrue(props[adv_key].get("x-advanced"), f"{adv_key} must set x-advanced: true")

    def test_zero_chinese_in_code_and_manifest(self) -> None:
        cjk_re = re.compile(r"[\u4e00-\u9fff]")
        for path in (JIRA_DIR / "main.py", Path(__file__)):
            content = path.read_text(encoding="utf-8")
            self.assertIsNone(cjk_re.search(content), f"Found Chinese characters in {path.name}")
        # Base manifest fields (outside explicit i18n / x-i18n overlays) must remain canonical English.
        manifest = json.loads((JIRA_DIR / "manifest.json").read_text(encoding="utf-8"))
        manifest.pop("i18n", None)
        for prop in manifest.get("configSchema", {}).get("properties", {}).values():
            if isinstance(prop, dict):
                prop.pop("x-i18n", None)
        self.assertIsNone(
            cjk_re.search(json.dumps(manifest, ensure_ascii=False)),
            "Found Chinese characters in base jira manifest.json fields",
        )

    def test_mcp_server_and_tool_annotations(self) -> None:
        self.assertEqual(jira_mod.conn._mcp_server_name, "jira")
        tools = jira_mod.conn._mcp_tools
        expected = {
            "jira_search": (True, False),
            "jira_get_issue": (True, False),
            "jira_get_transitions": (True, False),
            "jira_add_comment": (False, False),
            "jira_transition_issue": (False, False),
            "jira_update_issue": (False, False),
        }
        self.assertEqual(set(tools.keys()), set(expected.keys()))
        for name, (ro, dest) in expected.items():
            self.assertEqual(tools[name].read_only, ro, f"{name}.read_only mismatch")
            self.assertEqual(tools[name].destructive, dest, f"{name}.destructive mismatch")


class TestValidationAndSecurity(unittest.TestCase):
    def test_base_url_validation(self) -> None:
        self.assertEqual(jira_mod.validate_base_url("https://acme.atlassian.net/"), "https://acme.atlassian.net")
        self.assertEqual(jira_mod.validate_base_url("https://jira.corp.local/jira/"), "https://jira.corp.local/jira")
        self.assertEqual(jira_mod.validate_base_url("http://127.0.0.1:8080/jira/"), "http://127.0.0.1:8080/jira")
        self.assertEqual(jira_mod.validate_base_url("http://localhost:9000"), "http://localhost:9000")
        for bad in (
            "",
            "http://acme.atlassian.net",
            "http://jira.corp.local/jira",
            "ftp://acme.atlassian.net",
            "https://user:pass@acme.atlassian.net",
            "https://@acme.atlassian.net",
            "https://acme.atlassian.net?foo=1",
            "https://acme.atlassian.net#frag",
            "https://acme.atlassian.net/jira/../admin",
            "https://acme.atlassian.net/jira/%2e%2e/admin",
            "https://acme.atlassian.net/jira/%2e/admin",
            "https://acme.atlassian.net//jira",
        ):
            with self.assertRaises(ValueError, msg=f"Should reject {bad!r}"):
                jira_mod.validate_base_url(bad)

        for secret_url in (
            "ftp://acme.atlassian.net/jira?secret=topsecret123",
            "https://?secret=topsecret123",
            "ftp://alice:topsecret123@acme.atlassian.net/jira",
        ):
            with self.assertRaises(ValueError) as ctx_redact:
                jira_mod.validate_base_url(secret_url)
            self.assertNotIn("topsecret123", str(ctx_redact.exception))
            self.assertIn("<redacted>", str(ctx_redact.exception))

    def test_issue_and_project_key_validation(self) -> None:
        self.assertEqual(jira_mod.validate_issue_key("PROJ-123"), "PROJ-123")
        self.assertEqual(jira_mod.validate_issue_key("OPS_2-9"), "OPS_2-9")
        self.assertEqual(jira_mod.extract_issue_key("jira:PROJ-42"), "PROJ-42")
        for bad in ("", "proj-1", "PROJ-1/comment", "../PROJ-1", "1PROJ-1", "PROJ-", "PROJ-12345678901"):
            with self.assertRaises(ValueError, msg=f"Should reject issue key {bad!r}"):
                jira_mod.validate_issue_key(bad)

        self.assertEqual(jira_mod.parse_project_keys("PROJ, OPS_2, PROJ"), ["PROJ", "OPS_2"])
        self.assertEqual(jira_mod.parse_project_keys(""), [])
        for bad_proj in ("proj", "PROJ, ", "PROJ) OR 1=1", "123"):
            with self.assertRaises(ValueError, msg=f"Should reject projects {bad_proj!r}"):
                jira_mod.parse_project_keys(bad_proj)

    def test_jql_wrapping_preserves_order_by_and_quoted_strings(self) -> None:
        filt, order = jira_mod.split_jql_order_by('summary ~ "order by date" OR priority = High ORDER BY updated DESC')
        self.assertEqual(filt, 'summary ~ "order by date" OR priority = High')
        self.assertEqual(order, "ORDER BY updated DESC")

        # Lowercase order by
        filt_low, order_low = jira_mod.split_jql_order_by("project = PROJ order by created asc")
        self.assertEqual(filt_low, "project = PROJ")
        self.assertEqual(order_low, "order by created asc")

        eff = jira_mod.build_effective_jql(
            "assignee = currentUser() OR watcher = currentUser() ORDER BY updated DESC",
            projects=["PROJ", "OPS"],
            updated_lookback_minutes=10,
        )
        self.assertEqual(
            eff,
            'project IN (PROJ, OPS) AND (assignee = currentUser() OR watcher = currentUser()) AND updated >= "-10m" ORDER BY updated DESC',
        )

        # Empty / whitespace JQL falls back to DEFAULT_JQL
        for empty_jql in ("", "   "):
            self.assertEqual(
                jira_mod.build_effective_jql(empty_jql),
                "(assignee = currentUser() OR watcher = currentUser()) ORDER BY updated DESC",
            )

        # ORDER BY-only JQL (with and without filters)
        self.assertEqual(
            jira_mod.build_effective_jql("ORDER BY created ASC"),
            "ORDER BY created ASC",
        )
        self.assertEqual(
            jira_mod.build_effective_jql("ORDER BY created ASC", projects=["PROJ"], updated_lookback_minutes=5),
            'project IN (PROJ) AND updated >= "-5m" ORDER BY created ASC',
        )

    def test_clamped_config_limits(self) -> None:
        cfg = jira_mod.JiraConfig.from_dict(
            {
                "baseUrl": "https://acme.atlassian.net",
                "authMode": "cloud_basic",
                "email": "a@example.com",
                "apiToken": "tok",
                "pollIntervalSec": 2,
                "maxIssuesPerPoll": 999,
            }
        )
        self.assertEqual(cfg.poll_interval_sec, 15)
        self.assertEqual(cfg.max_issues_per_poll, 100)

        cfg2 = jira_mod.JiraConfig.from_dict(
            {
                "baseUrl": "https://acme.atlassian.net",
                "authMode": "server_pat",
                "apiToken": "tok",
                "pollIntervalSec": 99999,
                "maxIssuesPerPoll": 0,
            }
        )
        self.assertEqual(cfg2.poll_interval_sec, 3600)
        self.assertEqual(cfg2.max_issues_per_poll, 1)

        with self.assertRaises(ValueError):
            jira_mod.JiraConfig.from_dict(
                {
                    "baseUrl": "https://acme.atlassian.net",
                    "authMode": "server_pat",
                    "apiToken": "tok",
                    "caBundlePath": "/nonexistent/path/to/ca-bundle.pem",
                }
            )

    def test_retry_after_parsing(self) -> None:
        self.assertEqual(jira_mod.parse_retry_after_sec("12"), 12)
        self.assertEqual(jira_mod.parse_retry_after_sec("0"), 1)
        self.assertIsNone(jira_mod.parse_retry_after_sec(""))
        self.assertIsNone(jira_mod.parse_retry_after_sec("not-a-date"))
        # HTTP-date in the future parses to a positive integer
        import email.utils
        import time as _time

        future_hdr = email.utils.formatdate(_time.time() + 45, usegmt=True)
        parsed = jira_mod.parse_retry_after_sec(future_hdr)
        self.assertIsNotNone(parsed)
        self.assertGreaterEqual(parsed, 1)


class TestAdfConversion(unittest.TestCase):
    def test_adf_to_text_rich_nodes_and_plain_fallback(self) -> None:
        self.assertEqual(jira_mod.adf_to_text("Plain Server v2 body"), "Plain Server v2 body")
        self.assertEqual(jira_mod.adf_to_text(None), "")

        doc = {
            "type": "doc",
            "version": 1,
            "content": [
                {"type": "heading", "attrs": {"level": 2}, "content": [{"type": "text", "text": "Incident Report"}]},
                {
                    "type": "paragraph",
                    "content": [
                        {"type": "text", "text": "Owner: "},
                        {"type": "mention", "attrs": {"id": "acc1", "text": "@Alice"}},
                        {"type": "hardBreak"},
                        {"type": "text", "text": "Status", "marks": [{"type": "strong"}]},
                        {"type": "text", "text": " see "},
                        {
                            "type": "text",
                            "text": "Runbook",
                            "marks": [{"type": "link", "attrs": {"href": "https://docs.example.com/rb"}}],
                        },
                        {"type": "text", "text": " and "},
                        {"type": "inlineCard", "attrs": {"url": "https://acme.atlassian.net/browse/PROJ-1"}},
                    ],
                },
                {
                    "type": "bulletList",
                    "content": [
                        {"type": "listItem", "content": [_adf_para("First bullet")]},
                        {
                            "type": "listItem",
                            "content": [
                                _adf_para("Second bullet"),
                                {
                                    "type": "orderedList",
                                    "content": [
                                        {"type": "listItem", "content": [_adf_para("Nested step one")]},
                                    ],
                                },
                            ],
                        },
                    ],
                },
                {
                    "type": "codeBlock",
                    "attrs": {"language": "python"},
                    "content": [{"type": "text", "text": "print('hello')"}],
                },
                {
                    "type": "blockquote",
                    "content": [_adf_para("Check timeout threshold")],
                },
                {
                    "type": "table",
                    "content": [
                        {
                            "type": "tableRow",
                            "content": [
                                {"type": "tableHeader", "content": [_adf_para("Service")]},
                                {"type": "tableHeader", "content": [_adf_para("State")]},
                            ],
                        },
                        {
                            "type": "tableRow",
                            "content": [
                                {"type": "tableCell", "content": [_adf_para("Payments")]},
                                {"type": "tableCell", "content": [_adf_para("Degraded")]},
                            ],
                        },
                    ],
                },
            ],
        }
        rendered = jira_mod.adf_to_text(doc)
        self.assertIn("## Incident Report", rendered)
        self.assertIn("Owner: @Alice\n**Status** see [Runbook](https://docs.example.com/rb) and https://acme.atlassian.net/browse/PROJ-1", rendered)
        self.assertIn("- First bullet", rendered)
        self.assertIn("  1. Nested step one", rendered)
        self.assertIn("```python\nprint('hello')\n```", rendered)
        self.assertIn("> Check timeout threshold", rendered)
        self.assertIn("| Service | State |\n| --- | --- |\n| Payments | Degraded |", rendered)

    def test_text_to_adf_roundtrip_and_no_empty_text_nodes(self) -> None:
        md = (
            "# Root Cause\n\n"
            "Investigated **timeout** in `checkout()` with [Trace](https://trace.example.com/1).\n"
            "Line two here.\n\n"
            "- Item A\n"
            "- Item B\n\n"
            "1. Step one\n"
            "2. Step two\n\n"
            "> Quoted note\n\n"
            "```bash\ncurl https://example.com\n```\n\n"
            "| Metric | Value |\n"
            "| --- | --- |\n"
            "| p99 | 820ms |"
        )
        adf = jira_mod.text_to_adf(md)
        self.assertEqual(adf["type"], "doc")
        self.assertEqual(adf["version"], 1)

        # Ensure Jira Cloud invariant: no empty text nodes anywhere in the ADF tree.
        def _walk(node: Any) -> None:
            if isinstance(node, dict):
                if node.get("type") == "text":
                    self.assertTrue(bool(node.get("text")), "ADF text node must never be empty")
                for v in node.values():
                    _walk(v)
            elif isinstance(node, list):
                for item in node:
                    _walk(item)

        _walk(adf)

        roundtripped = jira_mod.adf_to_text(adf)
        self.assertIn("# Root Cause", roundtripped)
        self.assertIn("**timeout**", roundtripped)
        self.assertIn("`checkout()`", roundtripped)
        self.assertIn("[Trace](https://trace.example.com/1)", roundtripped)
        self.assertIn("- Item A\n- Item B", roundtripped)
        self.assertIn("1. Step one\n2. Step two", roundtripped)
        self.assertIn("> Quoted note", roundtripped)
        self.assertIn("```bash\ncurl https://example.com\n```", roundtripped)
        self.assertIn("| Metric | Value |\n| --- | --- |\n| p99 | 820ms |", roundtripped)

        # Unsafe link scheme is not turned into an ADF link mark.
        unsafe_adf = jira_mod.text_to_adf("[bad](javascript:alert(1))")
        self.assertNotIn('"type": "link"', json.dumps(unsafe_adf))


class TestCheckConfigCli(unittest.TestCase):
    def _run_cli(self, config: Dict[str, Any]) -> Tuple[int, Dict[str, Any]]:
        env = dict(os.environ)
        for k in list(env.keys()):
            if k.startswith("JIRA_"):
                env.pop(k, None)
        env["YCP_CONFIG_JSON"] = json.dumps(config)
        proc = subprocess.run(
            [sys.executable, str(JIRA_DIR / "main.py"), "--check-config"],
            capture_output=True,
            text=True,
            env=env,
            timeout=10,
            check=False,
        )
        return proc.returncode, json.loads(proc.stdout.strip())

    def test_check_config_cloud_and_server(self) -> None:
        cloud_state = MockJiraState(mode="cloud")
        with MockJiraServer(cloud_state) as srv:
            code, res = self._run_cli(
                {
                    "baseUrl": srv.base_url,
                    "authMode": "cloud_basic",
                    "email": "bot@example.com",
                    "apiToken": "cloud-secret-token",
                    "projects": "PROJ, OPS",
                }
            )
            self.assertEqual(code, 0)
            self.assertTrue(res["ok"])
            self.assertEqual(res["detail"], "Authenticated as Cloud Bot")

            # Missing email fails for cloud_basic
            code_no_email, res_no_email = self._run_cli(
                {
                    "baseUrl": srv.base_url,
                    "authMode": "cloud_basic",
                    "apiToken": "cloud-secret-token",
                }
            )
            self.assertEqual(code_no_email, 1)
            self.assertFalse(res_no_email["ok"])
            self.assertIn("email", res_no_email["error"].lower())

            # Invalid project key syntax fails
            code_bad_proj, res_bad_proj = self._run_cli(
                {
                    "baseUrl": srv.base_url,
                    "authMode": "cloud_basic",
                    "email": "bot@example.com",
                    "apiToken": "cloud-secret-token",
                    "projects": "bad-proj",
                }
            )
            self.assertEqual(code_bad_proj, 1)
            self.assertFalse(res_bad_proj["ok"])
            self.assertIn("project key", res_bad_proj["error"].lower())

        server_state = MockJiraState(mode="server", sub_path="/jira")
        with MockJiraServer(server_state) as srv:
            code_ok, res_ok = self._run_cli(
                {
                    "baseUrl": srv.base_url,
                    "authMode": "server_pat",
                    "apiToken": "server-pat-secret",
                }
            )
            self.assertEqual(code_ok, 0)
            self.assertTrue(res_ok["ok"])
            self.assertEqual(res_ok["detail"], "Authenticated as Server Admin")

            # Invalid PAT triggers 401
            code_401, res_401 = self._run_cli(
                {
                    "baseUrl": srv.base_url,
                    "authMode": "server_pat",
                    "apiToken": "wrong-pat",
                }
            )
            self.assertEqual(code_401, 1)
            self.assertFalse(res_401["ok"])
            self.assertIn("401", res_401["error"])


class TestCloudAndServerE2E(unittest.TestCase):
    def test_cloud_v3_baseline_incremental_polling_pagination_and_priority(self) -> None:
        state = MockJiraState(mode="cloud", page_size=2)
        state.add_issue(
            "PROJ-1",
            summary="Database connection leak",
            status="Open",
            priority="Medium",
            assignee={"accountId": "acc-self-001", "displayName": "Cloud Bot"},
            updated="2026-12-22T01:00:00.000+0000",
        )
        state.add_issue(
            "PROJ-2",
            summary="Checkout latency spike",
            status="In Progress",
            priority="High",
            assignee={"accountId": "acc-self-001", "displayName": "Cloud Bot"},
            updated="2026-12-22T01:05:00.000+0000",
            comments=[
                {
                    "id": "900",
                    "author": {"accountId": "acc-bob", "displayName": "Bob"},
                    "body": _adf_doc(_adf_para("Initial investigation started")),
                    "created": "2026-12-22T01:04:00.000+0000",
                }
            ],
        )
        state.add_issue(
            "PROJ-3",
            summary="Cleanup old feature flag",
            status="Open",
            priority="Low",
            assignee={"accountId": "acc-alice", "displayName": "Alice"},
            updated="2026-12-22T01:10:00.000+0000",
        )

        async def _run() -> None:
            with MockJiraServer(state) as srv:
                cfg = jira_mod.JiraConfig.from_dict(
                    {
                        "baseUrl": srv.base_url,
                        "authMode": "cloud_basic",
                        "email": "bot@example.com",
                        "apiToken": "cloud-secret-token",
                        "projects": "PROJ",
                        "watchComments": True,
                        "maxIssuesPerPoll": 30,
                    }
                )
                client = jira_mod.JiraClient(config=cfg)
                kv_store: Dict[str, str] = {}
                pushed: List[Dict[str, Any]] = []

                fake_conn = AsyncMock()
                fake_conn.kv_get.side_effect = lambda k: kv_store.get(k)
                fake_conn.kv_set.side_effect = lambda k, v: kv_store.__setitem__(k, v)
                fake_conn.push_event.side_effect = lambda **kw: pushed.append(kw) or {"results": [{"status": "accepted"}]}

                poller = jira_mod.JiraPoller(fake_conn, client)

                # 1. Baseline poll: traverses 2 pages (2 + 1 = 3 issues) via nextPageToken, emits 0 events.
                emitted_0 = await poller.poll_once(now_ms=1797902000000)
                self.assertEqual(emitted_0, 0)
                self.assertEqual(pushed, [])
                self.assertEqual(state.legacy_search_hits, 0)
                self.assertEqual(len(state.search_requests), 2)
                self.assertIn("nextPageToken", state.search_requests[1])
                self.assertEqual(set(poller.state.issues.keys()), {"PROJ-1", "PROJ-2", "PROJ-3"})
                self.assertIn(jira_mod.STATE_KV_KEY, kv_store)

                # 2. Mutate Jira state:
                # - Status change on PROJ-1
                state.issues["PROJ-1"]["fields"]["status"] = {"name": "In Progress"}
                state.issues["PROJ-1"]["fields"]["updated"] = "2026-12-22T01:12:00.000+0000"
                # - Self comment + teammate comment on PROJ-2
                state.append_comment(
                    "PROJ-2",
                    body=_adf_doc(_adf_para("Automated self reply - must not trigger loop")),
                    author=state.myself,
                    created="2026-12-22T01:13:00.000+0000",
                )
                bob_cid = state.append_comment(
                    "PROJ-2",
                    body=_adf_doc(
                        {
                            "type": "paragraph",
                            "content": [
                                {"type": "mention", "attrs": {"id": "acc-self-001", "text": "@Cloud Bot"}},
                                {"type": "text", "text": " please check p99 graph"},
                            ],
                        }
                    ),
                    author={"accountId": "acc-bob", "displayName": "Bob"},
                    created="2026-12-22T01:14:00.000+0000",
                )
                # - Self-only comment on PROJ-3 (should emit ZERO events, not even jira.issue.updated!)
                state.append_comment(
                    "PROJ-3",
                    body=_adf_doc(_adf_para("My own note on PROJ-3")),
                    author=state.myself,
                    created="2026-12-22T01:14:30.000+0000",
                )
                # - Brand-new Blocker ticket assigned to self
                state.add_issue(
                    "PROJ-4",
                    summary="Production payment outage",
                    status="Open",
                    priority="Blocker",
                    issue_type="Bug",
                    assignee={"accountId": "acc-self-001", "displayName": "Cloud Bot"},
                    description=_adf_doc(_adf_para("Stripe webhook calls returning 500")),
                    updated="2026-12-22T01:15:00.000+0000",
                )

                state.search_requests.clear()
                emitted_1 = await poller.poll_once(now_ms=1797902200000)
                self.assertEqual(state.legacy_search_hits, 0)
                # Verify incremental JQL includes project filter, updated window, and ORDER BY at end.
                inc_jql = state.search_requests[0]["jql"]
                self.assertIn("project IN (PROJ)", inc_jql)
                self.assertIn('updated >= "-', inc_jql)
                self.assertTrue(inc_jql.endswith("ORDER BY updated DESC"))
                # Verify multi-page traversal (4 issues with page_size=2 -> 2 requests).
                self.assertEqual(len(state.search_requests), 2)

                self.assertEqual(emitted_1, 3)
                by_type = {ev["event_type"]: ev for ev in pushed}
                self.assertEqual(
                    set(by_type.keys()),
                    {"jira.issue.status_changed", "jira.comment.created", "jira.issue.assigned"},
                )

                # Status transition event
                st_ev = by_type["jira.issue.status_changed"]
                self.assertEqual(st_ev["thread_id"], "jira:PROJ-1")
                self.assertTrue(st_ev["is_thread_scoped"])
                self.assertEqual(st_ev["channel_id"], "PROJ")
                self.assertEqual(st_ev["channel_type"], "ticket")
                self.assertEqual(st_ev["url"], f"{srv.base_url}/browse/PROJ-1")
                self.assertEqual(st_ev["meta"]["previousStatus"], "Open")
                self.assertEqual(st_ev["meta"]["status"], "In Progress")

                # Comment event (Bob's comment emitted, self comments on PROJ-2 & PROJ-3 skipped!)
                cm_ev = by_type["jira.comment.created"]
                self.assertEqual(cm_ev["thread_id"], "jira:PROJ-2")
                self.assertEqual(cm_ev["sender_name"], "Bob")
                self.assertEqual(cm_ev["reply_to_id"], bob_cid)
                self.assertIn("@Cloud Bot please check p99 graph", cm_ev["text"])
                self.assertNotIn("Automated self reply", cm_ev["text"])

                # New Blocker issue assigned to self -> high priority & severity
                as_ev = by_type["jira.issue.assigned"]
                self.assertEqual(as_ev["thread_id"], "jira:PROJ-4")
                self.assertEqual(as_ev["priority"], "high")
                self.assertEqual(as_ev["meta"]["severity"], "high")
                self.assertTrue(as_ev["addressed"])
                self.assertIn("Stripe webhook calls returning 500", as_ev["text"])

                # 3. No-op poll emits 0 events
                pushed.clear()
                emitted_2 = await poller.poll_once(now_ms=1797902300000)
                self.assertEqual(emitted_2, 0)
                self.assertEqual(pushed, [])

                # 4. Existing issue reassignment + general summary edit emit targeted events
                state.issues["PROJ-3"]["fields"]["assignee"] = {"accountId": "acc-self-001", "displayName": "Cloud Bot"}
                state.issues["PROJ-3"]["fields"]["updated"] = "2026-12-22T01:16:00.000+0000"
                state.issues["PROJ-1"]["fields"]["summary"] = "Database connection leak (updated scope)"
                state.issues["PROJ-1"]["fields"]["updated"] = "2026-12-22T01:17:00.000+0000"

                emitted_3 = await poller.poll_once(now_ms=1797902400000)
                self.assertEqual(emitted_3, 2)
                types_3 = {ev["event_type"]: ev for ev in pushed}
                self.assertEqual(set(types_3.keys()), {"jira.issue.assigned", "jira.issue.updated"})
                self.assertEqual(types_3["jira.issue.assigned"]["thread_id"], "jira:PROJ-3")
                self.assertEqual(types_3["jira.issue.assigned"]["meta"]["previousAssignee"], "acc-alice")
                self.assertEqual(types_3["jira.issue.updated"]["thread_id"], "jira:PROJ-1")
                self.assertIn("updated scope", types_3["jira.issue.updated"]["text"])

        asyncio.run(_run())

    def test_server_v2_subpath_startat_pagination_and_self_filter(self) -> None:
        state = MockJiraState(mode="server", sub_path="/jira", page_size=2)
        state.add_issue(
            "OPS-1",
            summary="Renew TLS certificate",
            status="Open",
            priority="Critical",
            assignee={"name": "srv-bot", "displayName": "Server Admin"},
            description="Renew cert on edge proxy",
            updated="2026-12-22T01:00:00.000+0000",
        )
        state.add_issue(
            "OPS-2",
            summary="Rotate DB replica",
            status="Open",
            priority="Medium",
            assignee={"name": "srv-bot", "displayName": "Server Admin"},
            description="Replica maintenance",
            updated="2026-12-22T01:02:00.000+0000",
        )
        state.add_issue(
            "OPS-3",
            summary="Audit IAM policies",
            status="Open",
            priority="Low",
            assignee={"name": "dev-jane", "displayName": "Jane"},
            description="Quarterly audit",
            updated="2026-12-22T01:04:00.000+0000",
        )

        async def _run() -> None:
            with MockJiraServer(state) as srv:
                cfg = jira_mod.JiraConfig.from_dict(
                    {
                        "baseUrl": srv.base_url,
                        "authMode": "server_pat",
                        "apiToken": "server-pat-secret",
                    }
                )
                client = jira_mod.JiraClient(config=cfg)
                kv_store: Dict[str, str] = {}
                pushed: List[Dict[str, Any]] = []
                fake_conn = AsyncMock()
                fake_conn.kv_get.side_effect = lambda k: kv_store.get(k)
                fake_conn.kv_set.side_effect = lambda k, v: kv_store.__setitem__(k, v)
                fake_conn.push_event.side_effect = lambda **kw: pushed.append(kw) or {"results": [{"status": "accepted"}]}

                poller = jira_mod.JiraPoller(fake_conn, client)
                self.assertEqual(await poller.poll_once(now_ms=1797902000000), 0)
                # Server v2 uses startAt pagination (page 1 startAt=0, page 2 startAt=2)
                self.assertEqual([r["startAt"] for r in state.search_requests], [0, 2])

                # Add self comment (by key) + teammate string comment on OPS-1
                state.append_comment(
                    "OPS-1",
                    body="Self note via server key",
                    author={"key": "JIRAUSER1001", "displayName": "Server Admin"},
                    created="2026-12-22T01:10:00.000+0000",
                )
                state.append_comment(
                    "OPS-1",
                    body="Edge proxy cert expires in 48h",
                    author={"name": "dev-jane", "displayName": "Jane"},
                    created="2026-12-22T01:11:00.000+0000",
                )

                emitted = await poller.poll_once(now_ms=1797902200000)
                self.assertEqual(emitted, 1)
                self.assertEqual(pushed[0]["event_type"], "jira.comment.created")
                self.assertEqual(pushed[0]["priority"], "high")
                self.assertEqual(pushed[0]["meta"]["severity"], "high")
                self.assertEqual(pushed[0]["sender_name"], "Jane")
                self.assertIn("Edge proxy cert expires in 48h", pushed[0]["text"])
                self.assertTrue(pushed[0]["url"].startswith(f"{srv.base_url}/browse/OPS-1"))

        asyncio.run(_run())

    def test_truncated_inline_comments_do_not_regress_cursor_on_noop_poll(self) -> None:
        state = MockJiraState(mode="cloud", page_size=10)
        state.search_inline_comment_limit = 20
        state.add_issue(
            "PROJ-100",
            summary="Long thread issue",
            status="Open",
            assignee={"accountId": "acc-self-001", "displayName": "Cloud Bot"},
            updated="2026-12-22T01:00:00.000+0000",
        )
        last_cid = ""
        for idx in range(1, 26):
            last_cid = state.append_comment(
                "PROJ-100",
                body=_adf_doc(_adf_para(f"Historical comment #{idx}")),
                author={"accountId": "acc-bob", "displayName": "Bob"},
                created=f"2026-12-22T01:{idx:02d}:00.000+0000",
            )

        async def _run() -> None:
            with MockJiraServer(state) as srv:
                cfg = jira_mod.JiraConfig.from_dict(
                    {
                        "baseUrl": srv.base_url,
                        "authMode": "cloud_basic",
                        "email": "bot@example.com",
                        "apiToken": "cloud-secret-token",
                    }
                )
                client = jira_mod.JiraClient(config=cfg)
                kv_store: Dict[str, str] = {}
                pushed: List[Dict[str, Any]] = []
                fake_conn = AsyncMock()
                fake_conn.kv_get.side_effect = lambda k: kv_store.get(k)
                fake_conn.kv_set.side_effect = lambda k, v: kv_store.__setitem__(k, v)
                fake_conn.push_event.side_effect = lambda **kw: pushed.append(kw) or {"results": [{"status": "accepted"}]}

                poller = jira_mod.JiraPoller(fake_conn, client)

                # Baseline sync fetches tail comments and records #25 as last_comment_id
                self.assertEqual(await poller.poll_once(now_ms=1797902000000), 0)
                self.assertEqual(poller.state.get_issue("PROJ-100")["last_comment_id"], last_cid)

                # No-op incremental poll receives truncated #1..#20 inline comments; cursor MUST NOT regress to #20!
                self.assertEqual(await poller.poll_once(now_ms=1797902100000), 0)
                self.assertEqual(poller.state.get_issue("PROJ-100")["last_comment_id"], last_cid)
                self.assertEqual(pushed, [])

                # Unrelated summary edit bumps updated; MUST emit only jira.issue.updated (zero replayed comments!)
                state.issues["PROJ-100"]["fields"]["summary"] = "Long thread issue (renamed)"
                state.issues["PROJ-100"]["fields"]["updated"] = "2026-12-22T01:40:00.000+0000"
                emitted = await poller.poll_once(now_ms=1797902200000)
                self.assertEqual(emitted, 1)
                self.assertEqual(pushed[0]["event_type"], "jira.issue.updated")
                self.assertEqual(poller.state.get_issue("PROJ-100")["last_comment_id"], last_cid)

        asyncio.run(_run())

    def test_omitted_search_comments_fetches_tail_past_20(self) -> None:
        state = MockJiraState(mode="cloud", page_size=10)
        state.omit_search_comments = True
        state.add_issue(
            "PROJ-200",
            summary="Search omits comments field",
            status="Open",
            assignee={"accountId": "acc-self-001", "displayName": "Cloud Bot"},
            updated="2026-12-22T01:00:00.000+0000",
        )
        cid_25 = ""
        for idx in range(1, 26):
            cid_25 = state.append_comment(
                "PROJ-200",
                body=_adf_doc(_adf_para(f"Comment #{idx}")),
                author={"accountId": "acc-bob", "displayName": "Bob"},
                created=f"2026-12-22T01:{idx:02d}:00.000+0000",
            )

        async def _run() -> None:
            with MockJiraServer(state) as srv:
                cfg = jira_mod.JiraConfig.from_dict(
                    {
                        "baseUrl": srv.base_url,
                        "authMode": "cloud_basic",
                        "email": "bot@example.com",
                        "apiToken": "cloud-secret-token",
                    }
                )
                client = jira_mod.JiraClient(config=cfg)
                kv_store: Dict[str, str] = {}
                pushed: List[Dict[str, Any]] = []
                fake_conn = AsyncMock()
                fake_conn.kv_get.side_effect = lambda k: kv_store.get(k)
                fake_conn.kv_set.side_effect = lambda k, v: kv_store.__setitem__(k, v)
                fake_conn.push_event.side_effect = lambda **kw: pushed.append(kw) or {"results": [{"status": "accepted"}]}

                poller = jira_mod.JiraPoller(fake_conn, client)

                # Baseline discovers total=25 on first /comment call and fetches tail (#6..#25)
                self.assertEqual(await poller.poll_once(now_ms=1797902000000), 0)
                self.assertEqual(poller.state.get_issue("PROJ-200")["last_comment_id"], cid_25)

                # Adding comment #26 emits ONLY #26
                cid_26 = state.append_comment(
                    "PROJ-200",
                    body=_adf_doc(_adf_para("Brand new comment #26")),
                    author={"accountId": "acc-bob", "displayName": "Bob"},
                    created="2026-12-22T01:30:00.000+0000",
                )
                emitted = await poller.poll_once(now_ms=1797902200000)
                self.assertEqual(emitted, 1)
                self.assertEqual(pushed[0]["event_type"], "jira.comment.created")
                self.assertEqual(pushed[0]["reply_to_id"], cid_26)
                self.assertIn("Brand new comment #26", pushed[0]["text"])
                self.assertEqual(poller.state.get_issue("PROJ-200")["last_comment_id"], cid_26)

        asyncio.run(_run())


class TestOutboxContextAndMcpTools(unittest.TestCase):
    def test_outbox_cloud_server_errors_and_no_redirect(self) -> None:
        cloud_state = MockJiraState(mode="cloud")
        cloud_state.add_issue("PROJ-10", summary="Outbox test")

        async def _run() -> None:
            with MockJiraServer(cloud_state) as srv:
                cfg_dict = {
                    "baseUrl": srv.base_url,
                    "authMode": "cloud_basic",
                    "email": "bot@example.com",
                    "apiToken": "cloud-secret-token",
                }
                with patch.object(jira_mod.conn, "config", cfg_dict):
                    # 1. Valid Cloud ADF comment reply
                    ext_id = await jira_mod.handle_outbox(
                        {
                            "action": "reply",
                            "target": {"threadId": "jira:PROJ-10"},
                            "payload": {"text": "Fixed in **commit** `abc123`"},
                        }
                    )
                    self.assertTrue(ext_id)
                    key, body = cloud_state.comment_posts[-1]
                    self.assertEqual(key, "PROJ-10")
                    self.assertEqual(body["type"], "doc")
                    self.assertIn("**commit**", jira_mod.adf_to_text(body))

                    # 2. Invalid issue key -> permanent OutboxError
                    with self.assertRaises(OutboxError) as ctx_bad:
                        await jira_mod.handle_outbox(
                            {"target": {"threadId": "jira:../etc/passwd"}, "payload": {"text": "hi"}}
                        )
                    self.assertEqual(ctx_bad.exception.disposition, "permanent")

                    # 3. 404 / 401 / 403 -> permanent OutboxError
                    with self.assertRaises(OutboxError) as ctx_404:
                        await jira_mod.handle_outbox(
                            {"target": {"threadId": "jira:PROJ-9999"}, "payload": {"text": "hi"}}
                        )
                    self.assertEqual(ctx_404.exception.disposition, "permanent")

                    for perm_code in (401, 403):
                        cloud_state.forced_status = (perm_code, {}, f"Denied {perm_code}")
                        try:
                            with self.assertRaises(OutboxError) as ctx_perm:
                                await jira_mod.handle_outbox(
                                    {"target": {"threadId": "jira:PROJ-10"}, "payload": {"text": "hi"}}
                                )
                            self.assertEqual(ctx_perm.exception.disposition, "permanent")
                        finally:
                            cloud_state.forced_status = None

                    # 4. 429 Rate Limit -> retryable OutboxError with retry_after_sec
                    cloud_state.forced_status = (429, {"Retry-After": "17"}, "Rate limit exceeded")
                    try:
                        with self.assertRaises(OutboxError) as ctx_429:
                            await jira_mod.handle_outbox(
                                {"target": {"threadId": "jira:PROJ-10"}, "payload": {"text": "retry me"}}
                            )
                        self.assertEqual(ctx_429.exception.disposition, "retryable")
                        self.assertEqual(ctx_429.exception.retry_after_sec, 17)
                    finally:
                        cloud_state.forced_status = None

                    # 5. 503 Service Unavailable -> retryable OutboxError
                    cloud_state.forced_status = (503, {}, "Upstream maintenance")
                    try:
                        with self.assertRaises(OutboxError) as ctx_503:
                            await jira_mod.handle_outbox(
                                {"target": {"threadId": "jira:PROJ-10"}, "payload": {"text": "retry me"}}
                            )
                        self.assertEqual(ctx_503.exception.disposition, "retryable")
                    finally:
                        cloud_state.forced_status = None

                    # 6. Malformed non-JSON 200 response -> retryable OutboxError (not permanent ValueError)
                    cloud_state.forced_raw_200 = b"<html><body>Temporary proxy error</body></html>"
                    try:
                        with self.assertRaises(OutboxError) as ctx_json:
                            await jira_mod.handle_outbox(
                                {"target": {"threadId": "jira:PROJ-10"}, "payload": {"text": "retry json"}}
                            )
                        self.assertEqual(ctx_json.exception.disposition, "retryable")
                    finally:
                        cloud_state.forced_raw_200 = None

                    # 7. 302 Redirect -> rejected permanently and redirect target never touched
                    cloud_state.forced_status = (
                        302,
                        {"Location": f"{srv.base_url}/redirect-target"},
                        "Moved",
                    )
                    try:
                        with self.assertRaises(OutboxError) as ctx_302:
                            await jira_mod.handle_outbox(
                                {"target": {"threadId": "jira:PROJ-10"}, "payload": {"text": "no leak"}}
                            )
                        self.assertEqual(ctx_302.exception.disposition, "permanent")
                        self.assertEqual(cloud_state.redirect_target_hits, 0)
                    finally:
                        cloud_state.forced_status = None

            # Server v2 outbox posts plain string and supports channelId fallback
            srv_state = MockJiraState(mode="server", sub_path="/jira")
            srv_state.add_issue("OPS-7", summary="Server outbox test")
            with MockJiraServer(srv_state) as srv:
                cfg_dict = {
                    "baseUrl": srv.base_url,
                    "authMode": "server_pat",
                    "apiToken": "server-pat-secret",
                }
                with patch.object(jira_mod.conn, "config", cfg_dict):
                    ext_id = await jira_mod.handle_outbox(
                        {"target": {"channelId": "OPS-7"}, "payload": {"text": "Server plain comment"}}
                    )
                    self.assertTrue(ext_id)
                    key, body = srv_state.comment_posts[-1]
                    self.assertEqual(key, "OPS-7")
                    self.assertEqual(body, "Server plain comment")

        asyncio.run(_run())

    def test_context_read_pagination_and_all_six_mcp_tools(self) -> None:
        state = MockJiraState(mode="cloud", page_size=2)
        state.add_issue(
            "PROJ-50",
            summary="Investigate OOM killer",
            status="Open",
            priority="Highest",
            description=_adf_doc(_adf_para("Worker container exited with code 137")),
            labels=["memory"],
        )
        for idx in range(1, 5):
            state.append_comment(
                "PROJ-50",
                body=_adf_doc(_adf_para(f"Comment #{idx}")),
                author={"accountId": f"acc-{idx}", "displayName": f"User {idx}"},
                created=f"2026-12-22T01:0{idx}:00.000+0000",
            )

        async def _run() -> None:
            with MockJiraServer(state) as srv:
                cfg_dict = {
                    "baseUrl": srv.base_url,
                    "authMode": "cloud_basic",
                    "email": "bot@example.com",
                    "apiToken": "cloud-secret-token",
                }
                with patch.object(jira_mod.conn, "config", cfg_dict):
                    # context/read pagination: limit=3 -> lead issue + 2 comments, nextCursor="2"
                    page1 = await jira_mod.handle_context({"botId": "b1", "threadId": "jira:PROJ-50", "limit": 3})
                    self.assertEqual(len(page1["messages"]), 3)
                    self.assertEqual(page1["messages"][0]["id"], "issue:PROJ-50")
                    self.assertIn("Worker container exited with code 137", page1["messages"][0]["text"])
                    self.assertEqual(page1["messages"][1]["text"], "Comment #1")
                    self.assertEqual(page1["messages"][2]["text"], "Comment #2")
                    self.assertEqual(page1["nextCursor"], "2")

                    page2 = await jira_mod.handle_context(
                        {"botId": "b1", "threadId": "jira:PROJ-50", "limit": 3, "cursor": page1["nextCursor"]}
                    )
                    self.assertEqual([m["text"] for m in page2["messages"]], ["Comment #3", "Comment #4"])
                    self.assertIsNone(page2["nextCursor"])

                    # 1. jira_search (must use /search/jql, never legacy /search)
                    s_res = await jira_mod.tool_jira_search({"jql": "project = PROJ ORDER BY updated DESC", "maxResults": 10})
                    self.assertEqual(s_res["count"], 1)
                    self.assertEqual(s_res["issues"][0]["key"], "PROJ-50")
                    self.assertEqual(state.legacy_search_hits, 0)

                    # 2. jira_get_issue
                    g_res = await jira_mod.tool_jira_get_issue({"issueKey": "PROJ-50", "commentLimit": 2})
                    self.assertEqual(g_res["description"], "Worker container exited with code 137")
                    self.assertEqual(g_res["commentCount"], 4)
                    self.assertEqual([c["body"] for c in g_res["comments"]], ["Comment #3", "Comment #4"])

                    # 3. jira_get_transitions
                    t_res = await jira_mod.tool_jira_get_transitions({"issueKey": "PROJ-50"})
                    self.assertEqual([t["name"] for t in t_res["transitions"]], ["Start Progress", "Resolve Issue"])

                    # 4. jira_add_comment
                    c_res = await jira_mod.tool_jira_add_comment({"issueKey": "PROJ-50", "body": "Heap dump captured"})
                    self.assertTrue(c_res["ok"])
                    self.assertTrue(c_res["commentId"])

                    # 5. jira_transition_issue (by name + optional comment, and by transition_id)
                    tr1 = await jira_mod.tool_jira_transition_issue(
                        {"issueKey": "PROJ-50", "name": "start progress", "comment": "Picking this up"}
                    )
                    self.assertTrue(tr1["ok"])
                    self.assertEqual(tr1["transitionId"], "11")
                    self.assertTrue(tr1.get("commentId"))
                    self.assertEqual(state.issues["PROJ-50"]["fields"]["status"]["name"], "In Progress")

                    tr2 = await jira_mod.tool_jira_transition_issue({"issueKey": "PROJ-50", "transition_id": "21"})
                    self.assertTrue(tr2["ok"])
                    self.assertEqual(state.issues["PROJ-50"]["fields"]["status"]["name"], "Done")

                    # 6. jira_update_issue (allowed fields + rejecting unknown fields)
                    u_res = await jira_mod.tool_jira_update_issue(
                        {
                            "issueKey": "PROJ-50",
                            "summary": "OOM killer fixed",
                            "description": "Increased memory limit to 2Gi",
                            "labels": ["memory", "resolved"],
                            "priority": "High",
                            "assignee": "acc-self-001",
                        }
                    )
                    self.assertTrue(u_res["ok"])
                    self.assertEqual(
                        u_res["updatedFields"],
                        ["assignee", "description", "labels", "priority", "summary"],
                    )
                    upd_fields = state.issues["PROJ-50"]["fields"]
                    self.assertEqual(upd_fields["summary"], "OOM killer fixed")
                    self.assertEqual(upd_fields["description"]["type"], "doc")
                    self.assertEqual(upd_fields["assignee"], {"accountId": "acc-self-001"})
                    self.assertEqual(upd_fields["priority"], {"name": "High"})

                    # Unassign
                    await jira_mod.tool_jira_update_issue({"issueKey": "PROJ-50", "assignee": "unassigned"})
                    self.assertIsNone(state.issues["PROJ-50"]["fields"]["assignee"])

                    # Reject unknown field
                    with self.assertRaises(ValueError):
                        await jira_mod.tool_jira_update_issue(
                            {"issueKey": "PROJ-50", "customfield_999": "nope"}
                        )

                    # Verify embedded LocalMcpHttpServer serves tools/list & tools/call cleanly
                    mcp_refs = jira_mod.conn._collect_mcp_servers()
                    try:
                        mcp_ref = mcp_refs[0]
                        self.assertEqual(mcp_ref["name"], "jira")
                        def _mcp_post(payload_obj: Dict[str, Any]) -> Dict[str, Any]:
                            r = urllib.request.Request(
                                mcp_ref["url"],
                                data=json.dumps(payload_obj).encode("utf-8"),
                                headers={
                                    "Content-Type": "application/json",
                                    "Authorization": mcp_ref["headers"]["Authorization"],
                                },
                                method="POST",
                            )
                            with urllib.request.urlopen(r, timeout=5) as resp:
                                return json.loads(resp.read().decode("utf-8"))

                        body = await asyncio.to_thread(
                            _mcp_post, {"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}
                        )
                        tool_names = {t["name"] for t in body["result"]["tools"]}
                        self.assertEqual(
                            tool_names,
                            {
                                "jira_search",
                                "jira_get_issue",
                                "jira_get_transitions",
                                "jira_add_comment",
                                "jira_transition_issue",
                                "jira_update_issue",
                            },
                        )

                        call_body = await asyncio.to_thread(
                            _mcp_post,
                            {
                                "jsonrpc": "2.0",
                                "id": 2,
                                "method": "tools/call",
                                "params": {
                                    "name": "jira_search",
                                    "arguments": {"jql": "project = PROJ", "maxResults": 5},
                                },
                            },
                        )
                        self.assertFalse(call_body["result"]["isError"])
                        parsed_tool_out = json.loads(call_body["result"]["content"][0]["text"])
                        self.assertEqual(parsed_tool_out["count"], 1)
                        self.assertEqual(parsed_tool_out["issues"][0]["key"], "PROJ-50")
                    finally:
                        if jira_mod.conn._local_mcp is not None:
                            jira_mod.conn._local_mcp.close()
                            jira_mod.conn._local_mcp = None

            # Verify Server/DC v2 MCP tools (plain string description, username assignee) & context/read
            srv_state = MockJiraState(mode="server", sub_path="/jira", page_size=2)
            srv_state.add_issue(
                "OPS-9",
                summary="Upgrade ingress",
                description="Plain wiki description",
                comments=[
                    {
                        "id": "501",
                        "author": {"name": "dev-jane", "displayName": "Jane"},
                        "body": "Plain text comment",
                        "created": "2026-12-22T01:00:00.000+0000",
                    }
                ],
            )
            with MockJiraServer(srv_state) as srv:
                cfg_dict = {
                    "baseUrl": srv.base_url,
                    "authMode": "server_pat",
                    "apiToken": "server-pat-secret",
                }
                with patch.object(jira_mod.conn, "config", cfg_dict):
                    ctx_srv = await jira_mod.handle_context({"botId": "b1", "threadId": "jira:OPS-9", "limit": 10})
                    self.assertEqual(len(ctx_srv["messages"]), 2)
                    self.assertIn("Plain wiki description", ctx_srv["messages"][0]["text"])
                    self.assertEqual(ctx_srv["messages"][1]["text"], "Plain text comment")

                    s_srv = await jira_mod.tool_jira_search({"jql": "project = OPS"})
                    self.assertEqual(s_srv["count"], 1)
                    self.assertEqual(s_srv["issues"][0]["url"], f"{srv.base_url}/browse/OPS-9")

                    await jira_mod.tool_jira_update_issue(
                        {
                            "issueKey": "OPS-9",
                            "description": "Updated plain text description",
                            "assignee": "dev-jane",
                        }
                    )
                    self.assertEqual(srv_state.issues["OPS-9"]["fields"]["description"], "Updated plain text description")
                    self.assertEqual(srv_state.issues["OPS-9"]["fields"]["assignee"], {"name": "dev-jane"})

        asyncio.run(_run())


class TestBoundedKvLruState(unittest.TestCase):
    def test_lru_eviction_and_strict_32kib_cap(self) -> None:
        st = jira_mod.JiraPollState(initialized=True, last_updated_ms=1797902000000)
        # Insert 600 issues with max-length fields
        for i in range(600):
            st.put_issue(
                f"LONGPROJECTKEY-{i}",
                status="Waiting For Customer Confirmation " + "X" * 50,
                assignee="account-id-" + "a" * 60,
                last_comment_id=str(1000000 + i),
                updated="2026-12-22T02:00:00.000+0000",
            )
        # Touch an earlier key to make it most-recently-used
        st.put_issue(
            "LONGPROJECTKEY-500",
            status="In Progress",
            assignee="acc-self-001",
            last_comment_id="9999999",
            updated="2026-12-22T02:10:00.000+0000",
        )

        serialized = st.trim_to_budget()
        raw_bytes = serialized.encode("utf-8")
        self.assertLess(len(raw_bytes), 32 * 1024, "Persisted KV state must stay strictly under 32 KiB")
        self.assertLessEqual(len(raw_bytes), jira_mod.MAX_STATE_BYTES)

        # Oldest keys were evicted; newest & recently-touched keys are preserved in LRU order.
        self.assertNotIn("LONGPROJECTKEY-0", st.issues)
        self.assertNotIn("LONGPROJECTKEY-100", st.issues)
        self.assertIn("LONGPROJECTKEY-599", st.issues)
        self.assertIn("LONGPROJECTKEY-500", st.issues)
        self.assertEqual(list(st.issues.keys())[-1], "LONGPROJECTKEY-500")

        # Round-trip reload preserves state accurately
        reloaded = jira_mod.JiraPollState.from_json(serialized)
        self.assertTrue(reloaded.initialized)
        self.assertEqual(reloaded.last_updated_ms, 1797902000000)
        self.assertEqual(reloaded.get_issue("LONGPROJECTKEY-500")["status"], "In Progress")

    def test_multibyte_utf8_lru_retains_recent_entries(self) -> None:
        st = jira_mod.JiraPollState(initialized=True, last_updated_ms=1797902000000)
        # 3-byte UTF-8 status/assignee strings (via unicode escapes so source remains ASCII/English)
        mb_status = "\u5f85\u5ba2\u6237\u786e\u8ba4" * 12  # 60 chars, 180 UTF-8 bytes
        mb_assignee = "\u5f20\u4e09\u6d4b\u8bd5" * 15  # 60 chars, 180 UTF-8 bytes
        for i in range(200):
            st.put_issue(
                f"MB-{i}",
                status=mb_status,
                assignee=mb_assignee,
                last_comment_id=str(5000 + i),
                updated="2026-12-22T02:00:00.000+0000",
            )
        serialized = st.trim_to_budget()
        raw_bytes = serialized.encode("utf-8")
        self.assertLessEqual(len(raw_bytes), jira_mod.MAX_STATE_BYTES)
        self.assertLess(len(raw_bytes), 32 * 1024)
        # Must NOT wipe the cache to 0 entries; dozens of recent entries fit in 28 KiB
        self.assertGreater(len(st.issues), 30)
        self.assertNotIn("MB-0", st.issues)
        self.assertIn("MB-199", st.issues)

    def test_from_json_handles_corrupted_last_updated_ms(self) -> None:
        st1 = jira_mod.JiraPollState.from_json(
            json.dumps({"initialized": True, "last_updated_ms": "not-an-int", "issues": {}})
        )
        self.assertTrue(st1.initialized)
        self.assertEqual(st1.last_updated_ms, 0)

        st2 = jira_mod.JiraPollState.from_json(
            json.dumps({"initialized": True, "last_updated_ms": True, "issues": {}})
        )
        self.assertEqual(st2.last_updated_ms, 0)


if __name__ == "__main__":
    unittest.main()
