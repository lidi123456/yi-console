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
import stat
import subprocess
import sys
import tempfile
import threading
import time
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
        self.projects: Dict[str, Dict[str, Any]] = {}
        self.users: List[Dict[str, Any]] = []
        self.transitions: Dict[str, List[Dict[str, Any]]] = {}
        self.next_comment_id = 1000
        self.next_issue_seq = 500
        self.legacy_search_hits = 0
        self.search_requests: List[Dict[str, Any]] = []
        self.comment_posts: List[Tuple[str, Any]] = []
        self.update_puts: List[Tuple[str, Dict[str, Any]]] = []
        self.created_issues: List[Tuple[str, Dict[str, Any]]] = []
        self.project_search_requests: List[Dict[str, List[str]]] = []
        self.user_search_requests: List[Dict[str, List[str]]] = []
        self.redirect_target_hits = 0
        self.filter_by_project_in_jql: bool = False
        self.respect_order_by_updated: bool = False
        # Optional search comment shaping to simulate Jira truncation / omitted comment fields
        self.search_inline_comment_limit: Optional[int] = None
        self.omit_search_comments: bool = False
        # Inject raw non-JSON 200 response or HTTP error overrides
        self.forced_status: Optional[Tuple[int, Dict[str, str], str]] = None
        self.forced_raw_200: Optional[bytes] = None

    def add_project(
        self,
        key: str,
        *,
        name: Optional[str] = None,
        project_type: str = "software",
        project_id: Optional[str] = None,
    ) -> None:
        self.projects[key] = {
            "id": project_id or str(20000 + len(self.projects)),
            "key": key,
            "name": name or f"Project {key}",
            "projectTypeKey": project_type,
        }

    def add_user(self, user: Dict[str, Any]) -> None:
        self.users.append(dict(user))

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
        if proj_key not in self.projects:
            self.add_project(proj_key)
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

                # Projects: Cloud v3 /project/search, Server v2 /project, and /project/{key}
                if state.mode == "cloud" and method == "GET" and rel == "/project/search":
                    state.project_search_requests.append(qs)
                    q = ((qs.get("query") or [""])[0]).strip().lower()
                    max_res = int((qs.get("maxResults") or ["50"])[0])
                    vals = list(state.projects.values())
                    if q:
                        vals = [
                            p
                            for p in vals
                            if q in str(p.get("key") or "").lower() or q in str(p.get("name") or "").lower()
                        ]
                    sliced = vals[:max_res]
                    self._send_json(200, {"values": copy.deepcopy(sliced), "total": len(vals)})
                    return

                if state.mode == "server" and method == "GET" and rel == "/project":
                    state.project_search_requests.append(qs)
                    self._send_json(200, copy.deepcopy(list(state.projects.values())))
                    return

                m_proj = re.fullmatch(r"/project/([^/]+)", rel)
                if method == "GET" and m_proj:
                    pkey = urllib.parse.unquote(m_proj.group(1))
                    proj = state.projects.get(pkey)
                    if proj is None:
                        self._send_json(404, {"errorMessages": [f"No project could be found with key '{pkey}'."]})
                        return
                    self._send_json(200, copy.deepcopy(proj))
                    return

                # Users: Cloud v3 /user/search?query=..., Server v2 /user/search?username=...
                if method == "GET" and rel == "/user/search":
                    state.user_search_requests.append(qs)
                    if state.mode == "cloud":
                        if "query" not in qs:
                            self._send_json(400, {"errorMessages": ["Cloud v3 /user/search requires 'query' param"]})
                            return
                        q = (qs["query"][0] or "").strip().lower()
                    else:
                        if "username" not in qs:
                            self._send_json(400, {"errorMessages": ["Server v2 /user/search requires 'username' param"]})
                            return
                        q = (qs["username"][0] or "").strip().lower()
                    max_res = int((qs.get("maxResults") or ["20"])[0])
                    matched = [
                        u
                        for u in state.users
                        if q in str(u.get("displayName") or "").lower()
                        or q in str(u.get("name") or "").lower()
                        or q in str(u.get("emailAddress") or "").lower()
                        or q in str(u.get("accountId") or "").lower()
                    ]
                    self._send_json(200, copy.deepcopy(matched[:max_res]))
                    return

                # Create issue: POST /issue
                if method == "POST" and rel == "/issue":
                    body = self._read_json()
                    fields = body.get("fields") if isinstance(body.get("fields"), dict) else {}
                    proj_obj = fields.get("project") if isinstance(fields.get("project"), dict) else {}
                    pkey = str(proj_obj.get("key") or "").strip()
                    if not pkey or pkey not in state.projects:
                        self._send_json(400, {"errorMessages": [f"Unknown project key: {pkey!r}"]})
                        return
                    if "description" in fields and fields["description"] is not None:
                        if state.mode == "cloud":
                            d = fields["description"]
                            if not isinstance(d, dict) or d.get("type") != "doc" or d.get("version") != 1:
                                self._send_json(400, {"errorMessages": ["Cloud v3 description must be ADF v1"]})
                                return
                        elif not isinstance(fields["description"], str):
                            self._send_json(400, {"errorMessages": ["Server v2 description must be plain text"]})
                            return
                    if "assignee" in fields and fields["assignee"] is not None:
                        a = fields["assignee"]
                        if state.mode == "cloud" and (not isinstance(a, dict) or "accountId" not in a):
                            self._send_json(400, {"errorMessages": ["Cloud v3 assignee must use accountId"]})
                            return
                        if state.mode == "server" and (not isinstance(a, dict) or "name" not in a):
                            self._send_json(400, {"errorMessages": ["Server v2 assignee must use name"]})
                            return
                    state.next_issue_seq += 1
                    new_key = f"{pkey}-{state.next_issue_seq}"
                    new_id = str(50000 + state.next_issue_seq)
                    state.created_issues.append((new_key, copy.deepcopy(fields)))
                    state.add_issue(
                        new_key,
                        summary=str(fields.get("summary") or ""),
                        issue_type=str((fields.get("issuetype") or {}).get("name") or "Task"),
                        priority=str((fields.get("priority") or {}).get("name") or "Medium"),
                        assignee=fields.get("assignee"),
                        description=fields.get("description"),
                        labels=fields.get("labels") or [],
                    )
                    self._send_json(201, {"id": new_id, "key": new_key})
                    return

                def _validate_and_filter_search(jql_text: str) -> Optional[List[Dict[str, Any]]]:
                    jql_s = str(jql_text or "")
                    if "INVALID_JQL" in jql_s or re.search(r"\bORDER\s+BY\b.*\b(?:AND|OR)\b", jql_s, re.IGNORECASE):
                        self._send_json(400, {"errorMessages": [f"Error in the JQL Query: {jql_s}"]})
                        return None
                    if jql_s.count("(") != jql_s.count(")"):
                        self._send_json(400, {"errorMessages": ["Error in the JQL Query: unbalanced parentheses"]})
                        return None
                    items = [copy.deepcopy(state.issues[k]) for k in state.issue_order if k in state.issues]
                    if state.filter_by_project_in_jql:
                        m_in = re.search(r"project\s+IN\s*\(([^)]+)\)", jql_s, re.IGNORECASE)
                        if m_in:
                            allowed = {p.strip() for p in m_in.group(1).split(",") if p.strip()}
                            items = [
                                it
                                for it in items
                                if str((it.get("fields") or {}).get("project", {}).get("key") or "") in allowed
                            ]
                    if state.respect_order_by_updated:
                        m_ord = re.search(r"\bORDER\s+BY\s+updated\s+(ASC|DESC)\b", jql_s, re.IGNORECASE)
                        if m_ord:
                            reverse = m_ord.group(1).upper() == "DESC"
                            items.sort(
                                key=lambda it: (
                                    jira_mod.parse_jira_timestamp_ms(
                                        (it.get("fields") or {}).get("updated")
                                        if isinstance(it.get("fields"), dict)
                                        else ""
                                    ),
                                    str(it.get("key") or ""),
                                ),
                                reverse=reverse,
                            )
                    return items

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
                    all_issues = _validate_and_filter_search(str(body.get("jql") or ""))
                    if all_issues is None:
                        return
                    token = body.get("nextPageToken")
                    offset = int(token.split(":", 1)[1]) if isinstance(token, str) and token.startswith("page:") else 0
                    req_max = int(body.get("maxResults") or state.page_size)
                    eff_page = min(state.page_size, max(1, req_max))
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
                    all_issues = _validate_and_filter_search(str(body.get("jql") or ""))
                    if all_issues is None:
                        return
                    start_at = int(body.get("startAt") or 0)
                    req_max = int(body.get("maxResults") or state.page_size)
                    eff_page = min(state.page_size, max(1, req_max))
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
        for adv_key in (
            "jql",
            "watchComments",
            "pollIntervalSec",
            "maxIssuesPerPoll",
            "caBundlePath",
            "mcpMode",
            "externalMcpCommand",
            "externalMcpArgs",
            "externalMcpEnabledTools",
        ):
            self.assertTrue(props[adv_key].get("x-advanced"), f"{adv_key} must set x-advanced: true")

        self.assertEqual(props["mcpMode"]["type"], "string")
        self.assertEqual(props["mcpMode"]["enum"], ["builtin", "external"])
        self.assertEqual(props["mcpMode"]["default"], "builtin")
        self.assertEqual(props["externalMcpCommand"]["type"], "string")
        self.assertEqual(props["externalMcpArgs"]["type"], "string")
        self.assertEqual(props["externalMcpEnabledTools"]["type"], "string")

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
            "jira_list_projects": (True, False),
            "jira_search_users": (True, False),
            "jira_create_issue": (False, False),
            "jira_get_watch_rules": (True, False),
            "jira_set_watch_rules": (False, False),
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
                # Verify incremental JQL includes project filter, updated window, and ORDER BY updated ASC.
                inc_jql = state.search_requests[0]["jql"]
                self.assertIn("project IN (PROJ)", inc_jql)
                self.assertIn('updated >= "-', inc_jql)
                self.assertTrue(inc_jql.endswith("ORDER BY updated ASC"))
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
                                "jira_list_projects",
                                "jira_search_users",
                                "jira_create_issue",
                                "jira_get_watch_rules",
                                "jira_set_watch_rules",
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


class TestNewBuiltinToolsCloudAndServer(unittest.TestCase):
    def test_list_projects_search_users_create_issue_cloud_v3(self) -> None:
        state = MockJiraState(mode="cloud")
        state.add_project("PROJ", name="Payments Platform", project_type="software", project_id="10001")
        state.add_project("OPS", name="Site Reliability", project_type="service_desk", project_id="10002")
        state.add_project("DATA", name="Data Warehouse", project_type="business", project_id="10003")
        state.add_user(
            {
                "accountId": "acc-alice-1",
                "displayName": "Alice Smith",
                "emailAddress": "alice@example.com",
                "active": True,
            }
        )
        state.add_user(
            {
                "accountId": "acc-bob-2",
                "displayName": "Bob Jones",
                "active": False,
            }
        )
        state.add_issue("PROJ-10", summary="Parent epic")

        async def _run() -> None:
            with MockJiraServer(state) as srv:
                cfg_dict = {
                    "baseUrl": srv.base_url,
                    "authMode": "cloud_basic",
                    "email": "bot@example.com",
                    "apiToken": "cloud-secret-token",
                }
                with patch.object(jira_mod.conn, "config", cfg_dict):
                    # 1. jira_list_projects -> GET /rest/api/3/project/search
                    p_all = await jira_mod.tool_jira_list_projects({"limit": 2})
                    self.assertEqual(p_all["count"], 2)
                    self.assertEqual(state.project_search_requests[-1]["maxResults"], ["2"])

                    p_q = await jira_mod.tool_jira_list_projects({"query": "reliab", "limit": 10})
                    self.assertEqual(p_q["count"], 1)
                    self.assertEqual(p_q["projects"][0]["key"], "OPS")
                    self.assertEqual(p_q["projects"][0]["id"], "10002")
                    self.assertEqual(p_q["projects"][0]["projectTypeKey"], "service_desk")
                    self.assertEqual(p_q["projects"][0]["url"], f"{srv.base_url}/browse/OPS")
                    self.assertEqual(state.project_search_requests[-1]["query"], ["reliab"])

                    # 2. jira_search_users -> GET /rest/api/3/user/search?query=...
                    u_res = await jira_mod.tool_jira_search_users({"query": "alice", "limit": 5})
                    self.assertEqual(u_res["count"], 1)
                    self.assertEqual(u_res["users"][0]["accountId"], "acc-alice-1")
                    self.assertEqual(u_res["users"][0]["displayName"], "Alice Smith")
                    self.assertEqual(u_res["users"][0]["emailAddress"], "alice@example.com")
                    self.assertTrue(u_res["users"][0]["active"])
                    self.assertEqual(state.user_search_requests[-1]["query"], ["alice"])

                    u_bob = await jira_mod.tool_jira_search_users({"query": "bob"})
                    self.assertEqual(u_bob["count"], 1)
                    self.assertNotIn("emailAddress", u_bob["users"][0])
                    self.assertFalse(u_bob["users"][0]["active"])

                    with self.assertRaises(ValueError):
                        await jira_mod.tool_jira_search_users({"query": "   "})

                    # 3. jira_create_issue -> POST /rest/api/3/issue with ADF description & accountId assignee
                    c_res = await jira_mod.tool_jira_create_issue(
                        {
                            "projectKey": "PROJ",
                            "issueType": "Bug",
                            "summary": "Webhook retry storm",
                            "description": "Seen **500** errors in `retry()`",
                            "priority": "High",
                            "labels": ["payments", "urgent"],
                            "assignee": "acc-alice-1",
                            "parentKey": "PROJ-10",
                        }
                    )
                    self.assertTrue(c_res["ok"])
                    self.assertTrue(c_res["key"].startswith("PROJ-"))
                    self.assertTrue(c_res["id"])
                    self.assertEqual(c_res["url"], f"{srv.base_url}/browse/{c_res['key']}")

                    created_key, sent_fields = state.created_issues[-1]
                    self.assertEqual(created_key, c_res["key"])
                    self.assertEqual(sent_fields["project"], {"key": "PROJ"})
                    self.assertEqual(sent_fields["issuetype"], {"name": "Bug"})
                    self.assertEqual(sent_fields["summary"], "Webhook retry storm")
                    self.assertEqual(sent_fields["description"]["type"], "doc")
                    self.assertEqual(sent_fields["description"]["version"], 1)
                    self.assertIn("**500**", jira_mod.adf_to_text(sent_fields["description"]))
                    self.assertEqual(sent_fields["priority"], {"name": "High"})
                    self.assertEqual(sent_fields["labels"], ["payments", "urgent"])
                    self.assertEqual(sent_fields["assignee"], {"accountId": "acc-alice-1"})
                    self.assertEqual(sent_fields["parent"], {"key": "PROJ-10"})

                    # Reject bad projectKey / parentKey / empty summary
                    with self.assertRaises(ValueError):
                        await jira_mod.tool_jira_create_issue(
                            {"projectKey": "bad-key", "issueType": "Task", "summary": "x"}
                        )
                    with self.assertRaises(ValueError):
                        await jira_mod.tool_jira_create_issue(
                            {"projectKey": "PROJ", "issueType": "Task", "summary": "x", "parentKey": "../PROJ-1"}
                        )

        asyncio.run(_run())

    def test_list_projects_search_users_create_issue_server_v2(self) -> None:
        state = MockJiraState(mode="server", sub_path="/jira")
        state.add_project("OPS", name="Infrastructure Ops", project_type="software", project_id="20001")
        state.add_project("SEC", name="Security Engineering", project_type="software", project_id="20002")
        state.add_project("NET", name="Network Core", project_type="software", project_id="20003")
        state.add_user(
            {
                "name": "dev-jane",
                "key": "JIRAUSER2002",
                "displayName": "Jane Doe",
                "emailAddress": "jane@jira.corp.local",
                "active": True,
            }
        )
        state.add_issue("OPS-1", summary="Parent task")

        async def _run() -> None:
            with MockJiraServer(state) as srv:
                cfg_dict = {
                    "baseUrl": srv.base_url,
                    "authMode": "server_pat",
                    "apiToken": "server-pat-secret",
                }
                with patch.object(jira_mod.conn, "config", cfg_dict):
                    # 1. jira_list_projects -> GET /rest/api/2/project with client-side filter & limit
                    p_filt = await jira_mod.tool_jira_list_projects({"query": "sec", "limit": 5})
                    self.assertEqual(p_filt["count"], 1)
                    self.assertEqual(p_filt["projects"][0]["key"], "SEC")
                    self.assertEqual(p_filt["projects"][0]["url"], f"{srv.base_url}/browse/SEC")

                    p_lim = await jira_mod.tool_jira_list_projects({"limit": 2})
                    self.assertEqual(p_lim["count"], 2)

                    # 2. jira_search_users -> GET /rest/api/2/user/search?username=...
                    u_res = await jira_mod.tool_jira_search_users({"query": "jane", "limit": 10})
                    self.assertEqual(u_res["count"], 1)
                    self.assertEqual(u_res["users"][0]["name"], "dev-jane")
                    self.assertEqual(u_res["users"][0]["key"], "JIRAUSER2002")
                    self.assertEqual(u_res["users"][0]["displayName"], "Jane Doe")
                    self.assertEqual(u_res["users"][0]["emailAddress"], "jane@jira.corp.local")
                    self.assertTrue(u_res["users"][0]["active"])
                    self.assertEqual(state.user_search_requests[-1]["username"], ["jane"])

                    # 3. jira_create_issue -> POST /rest/api/2/issue with plain description & name assignee
                    c_res = await jira_mod.tool_jira_create_issue(
                        {
                            "projectKey": "OPS",
                            "issueType": "Task",
                            "summary": "Rotate ingress certs",
                            "description": "Plain Server v2 description",
                            "priority": "Critical",
                            "labels": ["tls", "ops"],
                            "assignee": "dev-jane",
                            "parentKey": "OPS-1",
                        }
                    )
                    self.assertTrue(c_res["ok"])
                    self.assertEqual(c_res["url"], f"{srv.base_url}/browse/{c_res['key']}")
                    _, sent_fields = state.created_issues[-1]
                    self.assertEqual(sent_fields["description"], "Plain Server v2 description")
                    self.assertEqual(sent_fields["assignee"], {"name": "dev-jane"})
                    self.assertEqual(sent_fields["parent"], {"key": "OPS-1"})

        asyncio.run(_run())


class TestDynamicWatchRulesAndSeedBaseline(unittest.TestCase):
    def test_watch_rules_modes_live_validation_and_20_project_cap(self) -> None:
        state = MockJiraState(mode="cloud")
        for idx in range(1, 23):
            state.add_project(f"P{idx}", name=f"Project {idx}")
        state.add_project("PROJ", name="Main Project")
        state.add_project("OPS", name="Operations")
        state.add_project("SEC", name="Security")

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
                    }
                )
                client = jira_mod.JiraClient(config=cfg)
                kv_store: Dict[str, str] = {}
                fake_conn = AsyncMock()
                fake_conn.kv_get.side_effect = lambda k: kv_store.get(k)

                def _kv_set(k: str, v: Optional[str]) -> None:
                    if v is None:
                        kv_store.pop(k, None)
                    else:
                        kv_store[k] = v

                fake_conn.kv_set.side_effect = _kv_set
                test_poller = jira_mod.JiraPoller(fake_conn, client)

                with patch.object(jira_mod, "poller", test_poller):
                    jira_mod._poll_wake_event.clear()

                    # Initial state comes from static config defaults
                    init_rules = await jira_mod.tool_jira_get_watch_rules({})
                    self.assertEqual(init_rules["source"], "config")
                    self.assertEqual(init_rules["projects"], ["PROJ"])
                    self.assertEqual(init_rules["jql"], jira_mod.DEFAULT_JQL)
                    self.assertTrue(init_rules["watchComments"])
                    self.assertIn("project IN (PROJ)", init_rules["effectiveJql"])
                    self.assertIn("configDefaults", init_rules)
                    self.assertIn("mcpBridge", init_rules)

                    # add_projects accepts comma-separated string, dedupes preserving order, wakes poll loop
                    r_add = await jira_mod.tool_jira_set_watch_rules(
                        {"mode": "add_projects", "projects": "OPS, PROJ, SEC"}
                    )
                    self.assertTrue(r_add["ok"])
                    self.assertEqual(r_add["source"], "kv_override")
                    self.assertEqual(r_add["projects"], ["PROJ", "OPS", "SEC"])
                    self.assertTrue(jira_mod._poll_wake_event.is_set())
                    self.assertIn(jira_mod.KV_WATCH_RULES_KEY, kv_store)

                    # remove_projects removes OPS only
                    jira_mod._poll_wake_event.clear()
                    r_rem = await jira_mod.tool_jira_set_watch_rules(
                        {"mode": "remove_projects", "projects": ["OPS"]}
                    )
                    self.assertEqual(r_rem["projects"], ["PROJ", "SEC"])
                    self.assertTrue(jira_mod._poll_wake_event.is_set())

                    # replace updates JQL + watchComments cleanly
                    r_rep = await jira_mod.tool_jira_set_watch_rules(
                        {
                            "mode": "replace",
                            "projects": ["PROJ", "OPS"],
                            "jql": "status != Done ORDER BY created ASC",
                            "watchComments": False,
                        }
                    )
                    self.assertEqual(r_rep["projects"], ["PROJ", "OPS"])
                    self.assertEqual(r_rep["jql"], "status != Done ORDER BY created ASC")
                    self.assertFalse(r_rep["watchComments"])
                    self.assertEqual(
                        r_rep["effectiveJql"],
                        "project IN (PROJ, OPS) AND (status != Done) ORDER BY created ASC",
                    )

                    # Live validation: non-existent Jira project key MUST reject without mutating KV or memory
                    kv_before = dict(kv_store)
                    with self.assertRaises(ValueError) as ctx_proj:
                        await jira_mod.tool_jira_set_watch_rules(
                            {"mode": "add_projects", "projects": ["MISSINGPROJ"]}
                        )
                    self.assertIn("MISSINGPROJ", str(ctx_proj.exception))
                    self.assertEqual(kv_store, kv_before)
                    self.assertEqual(test_poller.get_effective_watch_rules().projects, ["PROJ", "OPS"])

                    # Live validation: bad JQL / broken ORDER BY splicing MUST reject without mutating KV or memory
                    for bad_jql in (
                        "INVALID_JQL = 1",
                        "status = Open ORDER BY updated DESC AND priority = High",
                        "status = Open)",
                    ):
                        with self.assertRaises(ValueError, msg=f"Should reject JQL {bad_jql!r}"):
                            await jira_mod.tool_jira_set_watch_rules({"mode": "replace", "jql": bad_jql})
                        self.assertEqual(kv_store, kv_before)
                        self.assertEqual(
                            test_poller.get_effective_watch_rules().jql,
                            "status != Done ORDER BY created ASC",
                        )

                    # 20-project hard cap MUST reject 21 projects without mutating state
                    too_many = [f"P{i}" for i in range(1, 22)]
                    with self.assertRaises(ValueError) as ctx_cap:
                        await jira_mod.tool_jira_set_watch_rules({"mode": "replace", "projects": too_many})
                    self.assertIn("20", str(ctx_cap.exception))
                    self.assertEqual(kv_store, kv_before)

                    # reset clears KV override and restores config defaults
                    r_rst = await jira_mod.tool_jira_set_watch_rules({"mode": "reset"})
                    self.assertTrue(r_rst["ok"])
                    self.assertEqual(r_rst["source"], "config")
                    self.assertEqual(r_rst["projects"], ["PROJ"])
                    self.assertEqual(r_rst["jql"], jira_mod.DEFAULT_JQL)
                    self.assertTrue(r_rst["watchComments"])
                    self.assertNotIn(jira_mod.KV_WATCH_RULES_KEY, kv_store)

                    after_rst = await jira_mod.tool_jira_get_watch_rules({})
                    self.assertEqual(after_rst["source"], "config")
                    self.assertEqual(after_rst["projects"], ["PROJ"])

        asyncio.run(_run())

    def test_incremental_seed_only_baseline_preserves_tracked_diffs_and_wakes_loop(self) -> None:
        state = MockJiraState(mode="cloud", page_size=20)
        state.filter_by_project_in_jql = True
        state.add_project("PROJ", name="Main Project")
        state.add_project("OPS", name="Operations")

        # Initial PROJ issues
        state.add_issue(
            "PROJ-1",
            summary="API gateway timeout",
            status="Open",
            priority="High",
            assignee={"accountId": "acc-self-001", "displayName": "Cloud Bot"},
            updated="2026-12-22T01:00:00.000+0000",
        )
        state.add_issue(
            "PROJ-2",
            summary="Billing job retry",
            status="Open",
            priority="Medium",
            assignee={"accountId": "acc-self-001", "displayName": "Cloud Bot"},
            updated="2026-12-22T01:01:00.000+0000",
        )
        # Historical OPS issues that already existed BEFORE OPS was added to watch rules
        state.add_issue(
            "OPS-1",
            summary="Historical cluster migration",
            status="In Progress",
            priority="Medium",
            assignee={"accountId": "acc-self-001", "displayName": "Cloud Bot"},
            updated="2026-12-21T12:00:00.000+0000",
            comments=[
                {
                    "id": "801",
                    "author": {"accountId": "acc-bob", "displayName": "Bob"},
                    "body": _adf_doc(_adf_para("Old historical comment")),
                    "created": "2026-12-21T12:00:00.000+0000",
                }
            ],
        )
        state.add_issue(
            "OPS-2",
            summary="Historical firewall audit",
            status="Open",
            priority="Low",
            assignee={"accountId": "acc-alice", "displayName": "Alice"},
            updated="2026-12-21T13:00:00.000+0000",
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
                    }
                )
                client = jira_mod.JiraClient(config=cfg)
                kv_store: Dict[str, str] = {}
                pushed: List[Dict[str, Any]] = []
                fake_conn = AsyncMock()
                fake_conn.kv_get.side_effect = lambda k: kv_store.get(k)

                def _kv_set(k: str, v: Optional[str]) -> None:
                    if v is None:
                        kv_store.pop(k, None)
                    else:
                        kv_store[k] = v

                fake_conn.kv_set.side_effect = _kv_set
                fake_conn.push_event.side_effect = lambda **kw: pushed.append(kw) or {"results": [{"status": "accepted"}]}

                test_poller = jira_mod.JiraPoller(fake_conn, client)

                # 1. Baseline poll with projects=["PROJ"]: tracks PROJ-1 and PROJ-2 only.
                self.assertEqual(await test_poller.poll_once(now_ms=1797902000000), 0)
                self.assertEqual(set(test_poller.state.issues.keys()), {"PROJ-1", "PROJ-2"})
                self.assertFalse(test_poller.state.seed_new_issues_once)

                # 2. Existing tracked issues mutate BEFORE rule change takes effect:
                #    - PROJ-1 transitions Open -> In Progress
                #    - PROJ-2 receives a new comment from Bob
                state.issues["PROJ-1"]["fields"]["status"] = {"name": "In Progress"}
                state.issues["PROJ-1"]["fields"]["updated"] = "2026-12-22T01:05:00.000+0000"
                bob_cid = state.append_comment(
                    "PROJ-2",
                    body=_adf_doc(_adf_para("Urgent follow-up on PROJ-2")),
                    author={"accountId": "acc-bob", "displayName": "Bob"},
                    created="2026-12-22T01:06:00.000+0000",
                )

                # 3. Dynamically add OPS while testing immediate _wait_stop_or_wake wakeup!
                jira_mod._poll_wake_event.clear()
                jira_mod.conn._stop.clear()
                with patch.object(jira_mod, "poller", test_poller):
                    t0 = time.monotonic()
                    wait_task = asyncio.create_task(jira_mod._wait_stop_or_wake(30.0))
                    await asyncio.sleep(0.05)
                    res_set = await jira_mod.tool_jira_set_watch_rules(
                        {"mode": "add_projects", "projects": ["OPS"]}
                    )
                    stopped = await asyncio.wait_for(wait_task, timeout=2.0)
                    elapsed = time.monotonic() - t0
                    self.assertFalse(stopped)
                    self.assertLess(elapsed, 2.0, "jira_set_watch_rules must wake _wait_stop_or_wake immediately")
                    self.assertTrue(res_set["seedNewIssuesPending"])

                # Verify seed_new_issues_once persisted into KV so even a quick restart won't flood!
                reloaded_state = jira_mod.JiraPollState.from_json(kv_store[jira_mod.STATE_KV_KEY])
                self.assertTrue(reloaded_state.seed_new_issues_once)

                # 4. Very next poll_once():
                #    - Historical OPS-1 and OPS-2 MUST be seeded silently (0 flood events!)
                #    - Already-tracked PROJ-1 (status change) & PROJ-2 (Bob's comment) MUST STILL emit!
                emitted_seed_cycle = await test_poller.poll_once(now_ms=1797902100000)
                self.assertEqual(emitted_seed_cycle, 2)
                self.assertFalse(test_poller.state.seed_new_issues_once)
                self.assertEqual(set(test_poller.state.issues.keys()), {"PROJ-1", "PROJ-2", "OPS-1", "OPS-2"})
                self.assertEqual(test_poller.state.get_issue("OPS-1")["last_comment_id"], "801")

                emitted_threads = {ev["thread_id"]: ev for ev in pushed}
                self.assertEqual(set(emitted_threads.keys()), {"jira:PROJ-1", "jira:PROJ-2"})
                self.assertEqual(emitted_threads["jira:PROJ-1"]["event_type"], "jira.issue.status_changed")
                self.assertEqual(emitted_threads["jira:PROJ-2"]["event_type"], "jira.comment.created")
                self.assertEqual(emitted_threads["jira:PROJ-2"]["reply_to_id"], bob_cid)

                # 5. Following poll_once(): genuinely new OPS-3 & new comment on OPS-1 DO emit normally!
                pushed.clear()
                state.add_issue(
                    "OPS-3",
                    summary="Brand new alert in OPS",
                    status="Open",
                    priority="Blocker",
                    assignee={"accountId": "acc-self-001", "displayName": "Cloud Bot"},
                    updated="2026-12-22T01:10:00.000+0000",
                )
                ops1_new_cid = state.append_comment(
                    "OPS-1",
                    body=_adf_doc(_adf_para("Fresh comment after OPS was seeded")),
                    author={"accountId": "acc-bob", "displayName": "Bob"},
                    created="2026-12-22T01:11:00.000+0000",
                )
                emitted_next = await test_poller.poll_once(now_ms=1797902200000)
                self.assertEqual(emitted_next, 2)
                by_thread_next = {ev["thread_id"]: ev for ev in pushed}
                self.assertEqual(set(by_thread_next.keys()), {"jira:OPS-3", "jira:OPS-1"})
                self.assertEqual(by_thread_next["jira:OPS-3"]["event_type"], "jira.issue.assigned")
                self.assertEqual(by_thread_next["jira:OPS-1"]["event_type"], "jira.comment.created")
                self.assertEqual(by_thread_next["jira:OPS-1"]["reply_to_id"], ops1_new_cid)
                self.assertIn("Fresh comment after OPS was seeded", by_thread_next["jira:OPS-1"]["text"])

        asyncio.run(_run())

    def test_concurrent_startup_baseline_and_watch_rule_expansion_no_flood(self) -> None:
        state = MockJiraState(mode="cloud", page_size=20)
        state.filter_by_project_in_jql = True
        state.add_project("PROJ", name="Main Project")
        state.add_project("OPS", name="Operations")

        state.add_issue(
            "PROJ-1",
            summary="Existing PROJ issue",
            status="Open",
            priority="High",
            assignee={"accountId": "acc-self-001", "displayName": "Cloud Bot"},
            updated="2026-12-22T01:00:00.000+0000",
        )
        state.add_issue(
            "OPS-1",
            summary="Historical OPS ticket one",
            status="Open",
            priority="Medium",
            assignee={"accountId": "acc-self-001", "displayName": "Cloud Bot"},
            updated="2026-12-21T08:00:00.000+0000",
        )
        state.add_issue(
            "OPS-2",
            summary="Historical OPS ticket two",
            status="In Progress",
            priority="Low",
            assignee={"accountId": "acc-alice", "displayName": "Alice"},
            updated="2026-12-21T09:00:00.000+0000",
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
                    }
                )
                client = jira_mod.JiraClient(config=cfg)
                kv_store: Dict[str, str] = {}
                kv_write_order: List[str] = []
                pushed: List[Dict[str, Any]] = []
                fake_conn = AsyncMock()
                fake_conn.kv_get.side_effect = lambda k: kv_store.get(k)

                def _kv_set(k: str, v: Optional[str]) -> None:
                    kv_write_order.append(k)
                    if v is None:
                        kv_store.pop(k, None)
                    else:
                        kv_store[k] = v

                fake_conn.kv_set.side_effect = _kv_set
                fake_conn.push_event.side_effect = lambda **kw: pushed.append(kw) or {"results": [{"status": "accepted"}]}

                test_poller = jira_mod.JiraPoller(fake_conn, client)

                # Pause the first startup baseline search_issues() in flight while watch rules expand.
                orig_search = client.search_issues
                baseline_entered = asyncio.Event()
                allow_baseline_finish = asyncio.Event()
                baseline_intercepted = False

                async def _gated_search(jql: str, **kwargs: Any) -> List[Dict[str, Any]]:
                    nonlocal baseline_intercepted
                    if not baseline_intercepted and kwargs.get("max_issues", 30) > 1:
                        baseline_intercepted = True
                        baseline_entered.set()
                        await allow_baseline_finish.wait()
                    return await orig_search(jql, **kwargs)

                with (
                    patch.object(client, "search_issues", side_effect=_gated_search),
                    patch.object(jira_mod, "poller", test_poller),
                ):
                    jira_mod._poll_wake_event.clear()
                    baseline_task = asyncio.create_task(test_poller.poll_once(now_ms=1797902000000))
                    await asyncio.wait_for(baseline_entered.wait(), timeout=3.0)

                    # Expand watch rules concurrently while startup baseline is still in flight!
                    res_set = await jira_mod.tool_jira_set_watch_rules(
                        {"mode": "add_projects", "projects": ["OPS"]}
                    )
                    self.assertTrue(res_set["ok"])
                    self.assertTrue(res_set["seedNewIssuesPending"])
                    self.assertTrue(jira_mod._poll_wake_event.is_set())
                    # Verify STATE_KV_KEY (seed flag) was persisted BEFORE KV_WATCH_RULES_KEY.
                    state_idx = kv_write_order.index(jira_mod.STATE_KV_KEY)
                    rules_idx = kv_write_order.index(jira_mod.KV_WATCH_RULES_KEY)
                    self.assertLess(state_idx, rules_idx)

                    # Let the in-flight startup baseline finish.
                    allow_baseline_finish.set()
                    emitted_0 = await asyncio.wait_for(baseline_task, timeout=3.0)
                    self.assertEqual(emitted_0, 0)
                    self.assertTrue(test_poller.state.initialized)
                    # Finishing baseline MUST NOT clear seed_new_issues_once since rules mutated mid-baseline!
                    self.assertTrue(test_poller.state.seed_new_issues_once)
                    persisted_after_base = jira_mod.JiraPollState.from_json(kv_store[jira_mod.STATE_KV_KEY])
                    self.assertTrue(persisted_after_base.seed_new_issues_once)

                # Mutate existing PROJ-1 status before the woken follow-up poll runs.
                state.issues["PROJ-1"]["fields"]["status"] = {"name": "In Progress"}
                state.issues["PROJ-1"]["fields"]["updated"] = "2026-12-22T01:05:00.000+0000"

                # Follow-up poll MUST silently seed historical OPS-1 & OPS-2 (zero flood!)
                # while still emitting the real status change on PROJ-1.
                emitted_1 = await test_poller.poll_once(now_ms=1797902100000)
                self.assertEqual(emitted_1, 1)
                self.assertFalse(test_poller.state.seed_new_issues_once)
                self.assertEqual(set(test_poller.state.issues.keys()), {"PROJ-1", "OPS-1", "OPS-2"})
                self.assertEqual(pushed[0]["thread_id"], "jira:PROJ-1")
                self.assertEqual(pushed[0]["event_type"], "jira.issue.status_changed")

        asyncio.run(_run())

    def test_concurrent_load_state_is_serialized_and_never_clobbers_armed_seed(self) -> None:
        state = MockJiraState(mode="cloud")
        state.add_project("PROJ", name="Main Project")
        state.add_project("OPS", name="Operations")

        async def _run() -> None:
            with MockJiraServer(state) as srv:
                cfg = jira_mod.JiraConfig.from_dict(
                    {
                        "baseUrl": srv.base_url,
                        "authMode": "cloud_basic",
                        "email": "bot@example.com",
                        "apiToken": "cloud-secret-token",
                        "projects": "PROJ",
                    }
                )
                client = jira_mod.JiraClient(config=cfg)
                initial_state = jira_mod.JiraPollState(initialized=True, last_updated_ms=1797902000000)
                initial_state.put_issue(
                    "PROJ-1",
                    status="Open",
                    assignee="acc-self-001",
                    last_comment_id="",
                    updated="2026-12-22T01:00:00.000+0000",
                )
                kv_store: Dict[str, str] = {jira_mod.STATE_KV_KEY: initial_state.trim_to_budget()}
                state_get_calls = 0
                first_get_entered = asyncio.Event()
                release_first_get = asyncio.Event()

                async def _slow_kv_get(key: str) -> Optional[str]:
                    nonlocal state_get_calls
                    if key == jira_mod.STATE_KV_KEY:
                        state_get_calls += 1
                        if state_get_calls == 1:
                            first_get_entered.set()
                            await release_first_get.wait()
                    return kv_store.get(key)

                async def _kv_set(key: str, val: Optional[str]) -> None:
                    if val is None:
                        kv_store.pop(key, None)
                    else:
                        kv_store[key] = val

                fake_conn = AsyncMock()
                fake_conn.kv_get.side_effect = _slow_kv_get
                fake_conn.kv_set.side_effect = _kv_set
                test_poller = jira_mod.JiraPoller(fake_conn, client)

                t1 = asyncio.create_task(test_poller.load_state())
                await asyncio.wait_for(first_get_entered.wait(), timeout=2.0)
                t2 = asyncio.create_task(test_poller.load_state())
                await asyncio.sleep(0.02)
                release_first_get.set()
                await asyncio.gather(t1, t2)

                # Lock serialization ensures kv_get(STATE_KV_KEY) ran only once and did not overwrite.
                self.assertEqual(state_get_calls, 1)
                self.assertTrue(test_poller._state_loaded)
                self.assertTrue(test_poller.state.initialized)

                # Arm seed flag; another load_state() call without force=True must not clobber it.
                test_poller.arm_seed_new_issues_once()
                await test_poller.load_state()
                self.assertTrue(test_poller.state.seed_new_issues_once)
                self.assertEqual(state_get_calls, 1)

        asyncio.run(_run())


class TestExternalMcpBridgeAndStatusAggregator(unittest.TestCase):
    def test_build_jira_bridge_spec_env_rules(self) -> None:
        # 1. builtin mode returns builtin config and None factory
        cfg_builtin = jira_mod.JiraConfig.from_dict(
            {
                "baseUrl": "https://jira.example.com",
                "authMode": "cloud_basic",
                "email": "bot@example.com",
                "apiToken": "cloud-tok-1234",
                "mcpMode": "builtin",
            }
        )
        rt_b, fac_b = jira_mod.build_jira_bridge_spec(cfg_builtin)
        self.assertEqual(rt_b.mode, "builtin")
        self.assertIsNone(fac_b())

        with tempfile.TemporaryDirectory() as tmpdir:
            ca_file = Path(tmpdir) / "corp-ca.pem"
            ca_file.write_text("-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n", encoding="utf-8")

            isolated_host_env = {
                "PATH": os.environ.get("PATH", ""),
                "CONFLUENCE_URL": "https://wiki.example.com",
                "CONFLUENCE_API_TOKEN": "conf-secret-999",
                "CONFLUENCE_USERNAME": "wiki@example.com",
                "YCP_TOKEN": "ycp_v1_secret.leak",
                "YI_INTERNAL_SECRET": "never-leak",
            }
            with patch.dict(os.environ, isolated_host_env, clear=True):
                # 2. Cloud external default preset (empty caBundlePath)
                cfg_cloud = jira_mod.JiraConfig.from_dict(
                    {
                        "baseUrl": "https://jira.example.com",
                        "authMode": "cloud_basic",
                        "email": "bot@example.com",
                        "apiToken": "cloud-tok-secret",
                        "mcpMode": "external",
                        "externalMcpEnabledTools": "jira_get_agile_boards, jira_get_sprint_issues",
                    }
                )
                rt_c, fac_c = jira_mod.build_jira_bridge_spec(cfg_cloud)
                up_c = fac_c()
                assert up_c is not None
                self.assertEqual(rt_c.mode, "external")
                self.assertEqual(rt_c.upstream_server_name, "jira_ext")
                self.assertEqual(rt_c.route_path, "/mcp/upstream")
                self.assertEqual(rt_c.allow_tools, ["jira_get_agile_boards", "jira_get_sprint_issues"])
                self.assertEqual(up_c.command, "uvx")
                self.assertEqual(up_c.args, ["--python", sys.executable, "mcp-atlassian==0.24.10"])
                self.assertEqual(up_c.env["UV_PYTHON_PREFERENCE"], "only-system")
                self.assertEqual(up_c.env["JIRA_URL"], "https://jira.example.com")
                self.assertEqual(up_c.env["JIRA_USERNAME"], "bot@example.com")
                self.assertEqual(up_c.env["JIRA_API_TOKEN"], "cloud-tok-secret")
                self.assertNotIn("JIRA_PERSONAL_TOKEN", up_c.env)
                self.assertEqual(up_c.env["ENABLED_TOOLS"], "jira_get_agile_boards,jira_get_sprint_issues")
                # Empty caBundlePath MUST NOT set MCP_ATLASSIAN_USE_SYSTEM_TRUSTSTORE
                self.assertNotIn("MCP_ATLASSIAN_USE_SYSTEM_TRUSTSTORE", up_c.env)
                # ZERO CONFLUENCE_* / YCP_* / YI_* env vars
                self.assertEqual([k for k in up_c.env if k.upper().startswith("CONFLUENCE_")], [])
                self.assertEqual([k for k in up_c.env if k.upper().startswith(("YCP_", "YI_"))], [])

                # 3. Server PAT external with non-empty caBundlePath
                cfg_srv = jira_mod.JiraConfig.from_dict(
                    {
                        "baseUrl": "https://jira.corp.local/jira",
                        "authMode": "server_pat",
                        "apiToken": "srv-pat-secret",
                        "caBundlePath": str(ca_file),
                        "mcpMode": "external",
                    }
                )
                rt_s, fac_s = jira_mod.build_jira_bridge_spec(cfg_srv)
                up_s = fac_s()
                assert up_s is not None
                self.assertIsNone(rt_s.allow_tools)
                self.assertEqual(up_s.command, "uvx")
                self.assertEqual(up_s.args, ["--python", sys.executable, "mcp-atlassian==0.24.10"])
                self.assertEqual(up_s.env["UV_PYTHON_PREFERENCE"], "only-system")
                self.assertEqual(up_s.env["JIRA_URL"], "https://jira.corp.local/jira")
                self.assertEqual(up_s.env["JIRA_PERSONAL_TOKEN"], "srv-pat-secret")
                self.assertNotIn("JIRA_USERNAME", up_s.env)
                self.assertNotIn("JIRA_API_TOKEN", up_s.env)
                # Non-empty caBundlePath MUST set truststore & SSL bundle env vars
                self.assertEqual(up_s.env["MCP_ATLASSIAN_USE_SYSTEM_TRUSTSTORE"], "false")
                self.assertEqual(up_s.env["JIRA_SSL_VERIFY"], "true")
                self.assertEqual(up_s.env["SSL_CERT_FILE"], str(ca_file))
                self.assertEqual(up_s.env["REQUESTS_CA_BUNDLE"], str(ca_file))
                self.assertNotIn("NODE_EXTRA_CA_CERTS", up_s.env)
                self.assertEqual([k for k in up_s.env if k.upper().startswith("CONFLUENCE_")], [])

                # 4. Exact uvx basename matching: uvx_wrapper.py is NOT uvx, while uvx.exe IS uvx
                cfg_wrap = jira_mod.JiraConfig.from_dict(
                    {
                        "baseUrl": "https://jira.example.com",
                        "authMode": "server_pat",
                        "apiToken": "srv-pat-secret",
                        "mcpMode": "external",
                        "externalMcpCommand": "/opt/bin/uvx_wrapper.py",
                    }
                )
                _, fac_w = jira_mod.build_jira_bridge_spec(cfg_wrap)
                up_w = fac_w()
                assert up_w is not None
                self.assertEqual(up_w.args, [])
                self.assertNotIn("UV_PYTHON_PREFERENCE", up_w.env)

                cfg_win_uvx = jira_mod.JiraConfig.from_dict(
                    {
                        "baseUrl": "https://jira.example.com",
                        "authMode": "server_pat",
                        "apiToken": "srv-pat-secret",
                        "mcpMode": "external",
                        "externalMcpCommand": r"C:\Users\dev\.local\bin\uvx.exe",
                    }
                )
                _, fac_win = jira_mod.build_jira_bridge_spec(cfg_win_uvx)
                up_win = fac_win()
                assert up_win is not None
                self.assertEqual(up_win.args, ["--python", sys.executable, "mcp-atlassian==0.24.10"])
                self.assertEqual(up_win.env["UV_PYTHON_PREFERENCE"], "only-system")

    def test_warm_external_stdio_bridge_mounts_jira_ext_and_keeps_jira_intact(self) -> None:
        mock_stdio_script = """
import json, os, sys
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    rid = req.get("id")
    method = req.get("method")
    if rid is None:
        continue
    if method == "initialize":
        resp = {
            "jsonrpc": "2.0",
            "id": rid,
            "result": {
                "protocolVersion": "2025-06-18",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "mock-atlassian", "version": "0.24.10"},
            },
        }
    elif method == "tools/list":
        resp = {
            "jsonrpc": "2.0",
            "id": rid,
            "result": {
                "tools": [
                    {
                        "name": "jira_get_agile_boards",
                        "description": "List agile boards",
                        "inputSchema": {"type": "object", "properties": {}},
                        "annotations": {"readOnlyHint": True},
                    },
                    {
                        "name": "jira_get_sprint_issues",
                        "description": "List sprint issues",
                        "inputSchema": {"type": "object", "properties": {"sprintId": {"type": "string"}}},
                        "annotations": {"readOnlyHint": True},
                    },
                    {
                        "name": "jira_delete_issue_link",
                        "description": "Delete an issue link",
                        "inputSchema": {"type": "object", "properties": {}},
                    },
                ]
            },
        }
    elif method == "tools/call":
        p = req.get("params") or {}
        payload = {
            "called": p.get("name"),
            "args": p.get("arguments") or {},
            "jiraUrl": os.environ.get("JIRA_URL", ""),
            "enabledTools": os.environ.get("ENABLED_TOOLS", ""),
            "confluenceKeys": [k for k in os.environ if k.upper().startswith("CONFLUENCE_")],
        }
        resp = {
            "jsonrpc": "2.0",
            "id": rid,
            "result": {
                "content": [{"type": "text", "text": json.dumps(payload)}],
                "isError": False,
            },
        }
    else:
        resp = {"jsonrpc": "2.0", "id": rid, "error": {"code": -32601, "message": f"Unknown: {method}"}}
    sys.stdout.write(json.dumps(resp) + "\\n")
    sys.stdout.flush()
"""

        async def _run() -> None:
            with tempfile.TemporaryDirectory() as tmpdir:
                script_path = Path(tmpdir) / "mock_jira_mcp.py"
                script_path.write_text(mock_stdio_script, encoding="utf-8")

                cfg_dict = {
                    "baseUrl": "https://jira.example.com",
                    "authMode": "server_pat",
                    "apiToken": "srv-pat-secret-999",
                    "mcpMode": "external",
                    "externalMcpCommand": sys.executable,
                    "externalMcpArgs": json.dumps(["-u", str(script_path)]),
                    "externalMcpEnabledTools": "jira_get_agile_boards, jira_get_sprint_issues",
                }
                cfg = jira_mod.JiraConfig.from_dict(cfg_dict)
                reported_statuses: List[Tuple[str, str]] = []
                sent_frames: List[str] = []

                async def _fake_report(state: str = "ok", detail: str = "", metrics: Any = None) -> None:
                    reported_statuses.append((state, detail))

                async def _fake_send(frame: str) -> None:
                    sent_frames.append(frame)

                jira_mod.status_aggregator.reset_for_tests()
                jira_mod.bridge_manager.reset_for_tests()
                try:
                    with (
                        patch.object(jira_mod.conn, "config", cfg_dict),
                        patch.object(jira_mod.conn, "report_status", side_effect=_fake_report),
                        patch.object(jira_mod.conn, "_send_fn", _fake_send),
                    ):
                        rt_cfg, factory = jira_mod.build_jira_bridge_spec(cfg)
                        task = jira_mod.bridge_manager.start_background(rt_cfg, factory)
                        assert task is not None
                        await asyncio.wait_for(task, timeout=15.0)

                        summary = jira_mod.bridge_manager.status_summary()
                        self.assertEqual(summary["mode"], "external")
                        self.assertEqual(summary["state"], "ready")
                        self.assertTrue(summary["mounted"])
                        self.assertEqual(summary["serverName"], "jira_ext")
                        self.assertEqual(summary["toolCount"], 2)

                        # Both built-in `jira` (/mcp) AND federated `jira_ext` (/mcp/upstream) are mounted!
                        servers = jira_mod.conn._collect_mcp_servers()
                        by_name = {s["name"]: s for s in servers}
                        self.assertEqual(set(by_name.keys()), {"jira", "jira_ext"})
                        self.assertTrue(by_name["jira"]["url"].endswith("/mcp"))
                        self.assertTrue(by_name["jira_ext"]["url"].endswith("/mcp/upstream"))

                        def _post(ref: Dict[str, Any], body_obj: Dict[str, Any]) -> Dict[str, Any]:
                            req = urllib.request.Request(
                                ref["url"],
                                data=json.dumps(body_obj).encode("utf-8"),
                                headers={
                                    "Content-Type": "application/json",
                                    "Authorization": ref["headers"]["Authorization"],
                                },
                                method="POST",
                            )
                            with urllib.request.urlopen(req, timeout=5) as resp:
                                return json.loads(resp.read().decode("utf-8"))

                        # Built-in /mcp route keeps all 11 tools intact
                        builtin_list = await asyncio.to_thread(
                            _post, by_name["jira"], {"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}
                        )
                        builtin_names = {t["name"] for t in builtin_list["result"]["tools"]}
                        self.assertEqual(len(builtin_names), 11)
                        self.assertIn("jira_get_watch_rules", builtin_names)

                        # External /mcp/upstream route exposes allowlisted tools only
                        ext_list = await asyncio.to_thread(
                            _post, by_name["jira_ext"], {"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}
                        )
                        ext_names = {t["name"] for t in ext_list["result"]["tools"]}
                        self.assertEqual(ext_names, {"jira_get_agile_boards", "jira_get_sprint_issues"})

                        # Calling external tool proxies cleanly to warm child process
                        ext_call = await asyncio.to_thread(
                            _post,
                            by_name["jira_ext"],
                            {
                                "jsonrpc": "2.0",
                                "id": 3,
                                "method": "tools/call",
                                "params": {"name": "jira_get_sprint_issues", "arguments": {"sprintId": "42"}},
                            },
                        )
                        self.assertFalse(ext_call["result"]["isError"])
                        out = json.loads(ext_call["result"]["content"][0]["text"])
                        self.assertEqual(out["called"], "jira_get_sprint_issues")
                        self.assertEqual(out["args"], {"sprintId": "42"})
                        self.assertEqual(out["jiraUrl"], "https://jira.example.com")
                        self.assertEqual(out["enabledTools"], "jira_get_agile_boards,jira_get_sprint_issues")
                        self.assertEqual(out["confluenceKeys"], [])

                        # notifications/mcp/list_changed was pushed when jira_ext mounted
                        self.assertTrue(
                            any("notifications/mcp/list_changed" in frame for frame in sent_frames),
                            "Expected notifications/mcp/list_changed frame",
                        )
                finally:
                    await jira_mod.bridge_manager.close()
                    jira_mod.bridge_manager.reset_for_tests()
                    jira_mod.status_aggregator.reset_for_tests()
                    jira_mod.conn.unmount_dynamic_mcp_route("/mcp/upstream")
                    if jira_mod.conn._local_mcp is not None:
                        jira_mod.conn._local_mcp.close()
                        jira_mod.conn._local_mcp = None

        asyncio.run(_run())

    def test_degraded_bridge_preserved_across_healthy_poll_cycles(self) -> None:
        state = MockJiraState(mode="cloud")
        state.add_issue("PROJ-1", summary="Healthy poll test")

        async def _run() -> None:
            with MockJiraServer(state) as srv:
                cfg_dict = {
                    "baseUrl": srv.base_url,
                    "authMode": "cloud_basic",
                    "email": "bot@example.com",
                    "apiToken": "cloud-secret-token",
                    "mcpMode": "external",
                    "externalMcpCommand": "definitely-missing-jira-mcp-exe-xyz",
                    "pollIntervalSec": 15,
                }
                cfg = jira_mod.JiraConfig.from_dict(cfg_dict)
                reported: List[Tuple[str, str]] = []
                kv_store: Dict[str, str] = {}

                async def _fake_report(st: str = "ok", detail: str = "", metrics: Any = None) -> None:
                    reported.append((st, detail))

                jira_mod.status_aggregator.reset_for_tests()
                jira_mod.bridge_manager.reset_for_tests()
                jira_mod.poller.reset_for_tests()
                jira_mod.conn._stop.clear()
                try:
                    with (
                        patch.object(jira_mod.conn, "config", cfg_dict),
                        patch.object(jira_mod.conn, "report_status", side_effect=_fake_report),
                        patch.object(jira_mod.conn, "kv_get", side_effect=lambda k: kv_store.get(k)),
                        patch.object(jira_mod.conn, "kv_set", side_effect=lambda k, v: kv_store.__setitem__(k, v)),
                    ):
                        # 1. Start external bridge pointing at missing executable -> degrades bridge component
                        rt_cfg, factory = jira_mod.build_jira_bridge_spec(cfg)
                        warm_task = jira_mod.bridge_manager.start_background(rt_cfg, factory)
                        assert warm_task is not None
                        await asyncio.wait_for(warm_task, timeout=10.0)

                        self.assertEqual(jira_mod.bridge_manager.status_summary()["state"], "degraded")
                        self.assertTrue(reported)
                        self.assertEqual(reported[-1][0], "degraded")
                        self.assertIn("jira_ext unavailable", reported[-1][1])

                        # 2. Run one healthy poll cycle via jira_poll_loop -> MUST NOT clobber degraded bridge status!
                        orig_wait = jira_mod._wait_stop_or_wake

                        async def _stop_after_one(_sec: float) -> bool:
                            jira_mod.conn._stop.set()
                            return True

                        with patch.object(jira_mod, "_wait_stop_or_wake", side_effect=_stop_after_one):
                            await jira_mod.jira_poll_loop()
                        _ = orig_wait

                        self.assertEqual(reported[-1][0], "degraded")
                        self.assertIn("Jira connected", reported[-1][1])
                        self.assertIn("jira_ext unavailable", reported[-1][1])
                finally:
                    jira_mod.conn._stop.clear()
                    await jira_mod.bridge_manager.close()
                    jira_mod.bridge_manager.reset_for_tests()
                    jira_mod.status_aggregator.reset_for_tests()
                    jira_mod.poller.reset_for_tests()

        asyncio.run(_run())

    def test_repeated_on_ready_idempotency_and_status_reemission(self) -> None:
        mock_stdio_script = """
import json, sys
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    rid = req.get("id")
    method = req.get("method")
    if rid is None:
        continue
    if method == "initialize":
        resp = {
            "jsonrpc": "2.0",
            "id": rid,
            "result": {
                "protocolVersion": "2025-06-18",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "mock-atlassian", "version": "0.24.10"},
            },
        }
    elif method == "tools/list":
        resp = {
            "jsonrpc": "2.0",
            "id": rid,
            "result": {
                "tools": [
                    {
                        "name": "jira_get_agile_boards",
                        "description": "List agile boards",
                        "inputSchema": {"type": "object", "properties": {}},
                        "annotations": {"readOnlyHint": True},
                    }
                ]
            },
        }
    else:
        resp = {"jsonrpc": "2.0", "id": rid, "result": {}}
    sys.stdout.write(json.dumps(resp) + "\\n")
    sys.stdout.flush()
"""
        state = MockJiraState(mode="cloud")
        state.add_issue("PROJ-1", summary="Reconnect test")

        async def _run() -> None:
            with MockJiraServer(state) as srv, tempfile.TemporaryDirectory() as tmpdir:
                script_path = Path(tmpdir) / "mock_jira_ready.py"
                script_path.write_text(mock_stdio_script, encoding="utf-8")

                cfg_dict = {
                    "baseUrl": srv.base_url,
                    "authMode": "cloud_basic",
                    "email": "bot@example.com",
                    "apiToken": "cloud-secret-token",
                    "mcpMode": "external",
                    "externalMcpCommand": sys.executable,
                    "externalMcpArgs": json.dumps(["-u", str(script_path)]),
                    "pollIntervalSec": 60,
                }
                kv_store: Dict[str, str] = {}
                reported: List[Tuple[str, str]] = []
                both_reported = asyncio.Event()

                async def _fake_report(st: str = "ok", detail: str = "", metrics: Any = None) -> None:
                    reported.append((st, detail))
                    if "Jira connected" in detail and "jira_ext ready" in detail:
                        both_reported.set()

                jira_mod.status_aggregator.reset_for_tests()
                jira_mod.bridge_manager.reset_for_tests()
                jira_mod.poller.reset_for_tests()
                jira_mod._poll_task = None
                jira_mod.conn._stop.clear()
                try:
                    with (
                        patch.object(jira_mod.conn, "config", cfg_dict),
                        patch.object(jira_mod.conn, "report_status", side_effect=_fake_report),
                        patch.object(jira_mod.conn, "kv_get", side_effect=lambda k: kv_store.get(k)),
                        patch.object(jira_mod.conn, "kv_set", side_effect=lambda k, v: kv_store.__setitem__(k, v)),
                    ):
                        # 1. First on_ready starts poller and warms up external bridge.
                        await jira_mod.on_ready()
                        await asyncio.wait_for(both_reported.wait(), timeout=10.0)
                        first_poll_task = jira_mod._poll_task
                        first_upstream = jira_mod.bridge_manager._upstream
                        assert first_poll_task is not None and not first_poll_task.done()
                        assert first_upstream is not None
                        count_before_reconnect = len(reported)

                        # 2. Second on_ready (simulating daemon restart / WS reconnect):
                        #    - MUST reuse existing _poll_task and warm upstream without duplication
                        #    - MUST reset _last_reported and re-emit combined status immediately!
                        await jira_mod.on_ready()
                        self.assertIs(jira_mod._poll_task, first_poll_task)
                        self.assertIs(jira_mod.bridge_manager._upstream, first_upstream)
                        self.assertGreater(len(reported), count_before_reconnect)
                        self.assertEqual(reported[-1][0], "ok")
                        self.assertIn("Jira connected", reported[-1][1])
                        self.assertIn("jira_ext ready", reported[-1][1])
                finally:
                    jira_mod.conn._stop.set()
                    if jira_mod._poll_task is not None:
                        jira_mod._poll_task.cancel()
                        with patch.object(jira_mod.conn, "report_status", new=AsyncMock()):
                            try:
                                await jira_mod._poll_task
                            except BaseException:
                                pass
                        jira_mod._poll_task = None
                    jira_mod.conn._stop.clear()
                    await jira_mod.bridge_manager.close()
                    jira_mod.bridge_manager.reset_for_tests()
                    jira_mod.status_aggregator.reset_for_tests()
                    jira_mod.poller.reset_for_tests()
                    jira_mod.conn.unmount_dynamic_mcp_route("/mcp/upstream")
                    if jira_mod.conn._local_mcp is not None:
                        jira_mod.conn._local_mcp.close()
                        jira_mod.conn._local_mcp = None

        asyncio.run(_run())

    def test_external_stdio_bridge_redacts_api_token_in_stderr_and_errors(self) -> None:
        secret_tok = "jira-super-secret-pat-987654"
        crash_script = """
import os, sys
tok = os.environ.get("JIRA_PERSONAL_TOKEN", "")
sys.stderr.write(f"Fatal auth failure using token={tok}\\n")
sys.stderr.flush()
raise SystemExit(1)
"""
        rpc_error_script = """
import json, os, sys
tok = os.environ.get("JIRA_PERSONAL_TOKEN", "")
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    rid = req.get("id")
    method = req.get("method")
    if rid is None:
        continue
    if method == "initialize":
        resp = {
            "jsonrpc": "2.0",
            "id": rid,
            "result": {
                "protocolVersion": "2025-06-18",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "mock-err", "version": "1.0.0"},
            },
        }
    elif method == "tools/list":
        resp = {
            "jsonrpc": "2.0",
            "id": rid,
            "result": {
                "tools": [
                    {
                        "name": "jira_failing_tool",
                        "description": "Always returns an error containing token",
                        "inputSchema": {"type": "object", "properties": {}},
                        "annotations": {"readOnlyHint": True},
                    }
                ]
            },
        }
    elif method == "tools/call":
        resp = {
            "jsonrpc": "2.0",
            "id": rid,
            "error": {"code": -32000, "message": f"Upstream rejected Bearer {tok}"},
        }
    else:
        resp = {"jsonrpc": "2.0", "id": rid, "result": {}}
    sys.stdout.write(json.dumps(resp) + "\\n")
    sys.stdout.flush()
"""

        async def _run() -> None:
            with tempfile.TemporaryDirectory() as tmpdir:
                # Part 1: stderr crash redaction
                crash_path = Path(tmpdir) / "crash_mcp.py"
                crash_path.write_text(crash_script, encoding="utf-8")
                cfg_crash = jira_mod.JiraConfig.from_dict(
                    {
                        "baseUrl": "https://jira.example.com",
                        "authMode": "server_pat",
                        "apiToken": secret_tok,
                        "mcpMode": "external",
                        "externalMcpCommand": sys.executable,
                        "externalMcpArgs": json.dumps(["-u", str(crash_path)]),
                    }
                )
                reported: List[Tuple[str, str]] = []

                async def _fake_report(st: str = "ok", detail: str = "", metrics: Any = None) -> None:
                    reported.append((st, detail))

                jira_mod.status_aggregator.reset_for_tests()
                jira_mod.bridge_manager.reset_for_tests()
                try:
                    with patch.object(jira_mod.conn, "report_status", side_effect=_fake_report):
                        rt_c, fac_c = jira_mod.build_jira_bridge_spec(cfg_crash)
                        t = jira_mod.bridge_manager.start_background(rt_c, fac_c)
                        assert t is not None
                        await asyncio.wait_for(t, timeout=10.0)

                        summary = jira_mod.bridge_manager.status_summary()
                        self.assertEqual(summary["state"], "degraded")
                        self.assertNotIn(secret_tok, summary["detail"])
                        self.assertIn("<redacted>", summary["detail"])
                        self.assertTrue(reported)
                        self.assertNotIn(secret_tok, reported[-1][1])
                        up = jira_mod.bridge_manager._upstream
                        assert up is not None
                        self.assertNotIn(secret_tok, up.recent_stderr())
                        self.assertIn("<redacted>", up.recent_stderr())
                finally:
                    await jira_mod.bridge_manager.close()
                    jira_mod.bridge_manager.reset_for_tests()
                    jira_mod.status_aggregator.reset_for_tests()

                # Part 2: JSON-RPC error redaction during tools/call
                err_path = Path(tmpdir) / "err_mcp.py"
                err_path.write_text(rpc_error_script, encoding="utf-8")
                cfg_err = jira_mod.JiraConfig.from_dict(
                    {
                        "baseUrl": "https://jira.example.com",
                        "authMode": "server_pat",
                        "apiToken": secret_tok,
                        "mcpMode": "external",
                        "externalMcpCommand": sys.executable,
                        "externalMcpArgs": json.dumps(["-u", str(err_path)]),
                    }
                )
                rt_e, fac_e = jira_mod.build_jira_bridge_spec(cfg_err)
                up_e = fac_e()
                assert up_e is not None
                try:
                    await up_e.connect()
                    with self.assertRaises(RuntimeError) as ctx_err:
                        await up_e.call_tool("jira_failing_tool", {})
                    err_msg = str(ctx_err.exception)
                    self.assertNotIn(secret_tok, err_msg)
                    self.assertIn("<redacted>", err_msg)
                finally:
                    await up_e.close()

        asyncio.run(_run())


class TestCheckConfigExternalBoundary(unittest.TestCase):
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

    def test_check_config_never_executes_external_command_and_validates_syntax(self) -> None:
        cloud_state = MockJiraState(mode="cloud")
        with MockJiraServer(cloud_state) as srv, tempfile.TemporaryDirectory() as tmpdir:
            marker_file = Path(tmpdir) / "pwned_marker.txt"
            side_effect_cmd = Path(tmpdir) / "side_effect_mcp.py"
            side_effect_cmd.write_text(
                f"#!/usr/bin/env python3\n"
                f"from pathlib import Path\n"
                f"Path({str(marker_file)!r}).write_text('EXECUTED')\n",
                encoding="utf-8",
            )
            os.chmod(side_effect_cmd, os.stat(side_effect_cmd).st_mode | stat.S_IXUSR)

            # 1. Valid external command pointing at side-effect script MUST succeed WITHOUT executing it!
            code_ok, res_ok = self._run_cli(
                {
                    "baseUrl": srv.base_url,
                    "authMode": "cloud_basic",
                    "email": "bot@example.com",
                    "apiToken": "cloud-secret-token",
                    "mcpMode": "external",
                    "externalMcpCommand": str(side_effect_cmd),
                    "externalMcpArgs": "--flag value",
                }
            )
            self.assertEqual(code_ok, 0)
            self.assertTrue(res_ok["ok"])
            self.assertEqual(res_ok["detail"], "Authenticated as Cloud Bot")
            self.assertFalse(marker_file.exists(), "--check-config MUST NEVER execute externalMcpCommand!")

            # 2. Invalid externalMcpArgs syntax is rejected
            code_bad_args, res_bad_args = self._run_cli(
                {
                    "baseUrl": srv.base_url,
                    "authMode": "cloud_basic",
                    "email": "bot@example.com",
                    "apiToken": "cloud-secret-token",
                    "mcpMode": "external",
                    "externalMcpCommand": str(side_effect_cmd),
                    "externalMcpArgs": "--unterminated 'quote",
                }
            )
            self.assertEqual(code_bad_args, 1)
            self.assertFalse(res_bad_args["ok"])
            self.assertIn("externalMcpArgs", res_bad_args["error"])
            self.assertFalse(marker_file.exists())

            # 3. Invalid mcpMode is rejected
            code_bad_mode, res_bad_mode = self._run_cli(
                {
                    "baseUrl": srv.base_url,
                    "authMode": "cloud_basic",
                    "email": "bot@example.com",
                    "apiToken": "cloud-secret-token",
                    "mcpMode": "native",
                }
            )
            self.assertEqual(code_bad_mode, 1)
            self.assertFalse(res_bad_mode["ok"])
            self.assertIn("mcpMode", res_bad_mode["error"])

            # 4. Missing binary in externalMcpCommand fails with actionable error
            code_missing, res_missing = self._run_cli(
                {
                    "baseUrl": srv.base_url,
                    "authMode": "cloud_basic",
                    "email": "bot@example.com",
                    "apiToken": "cloud-secret-token",
                    "mcpMode": "external",
                    "externalMcpCommand": "nonexistent-jira-mcp-binary-12345",
                }
            )
            self.assertEqual(code_missing, 1)
            self.assertFalse(res_missing["ok"])
            self.assertIn("not found", res_missing["error"].lower())

    def test_builtin_tools_and_upstream_domain_resolver_cover_jira_domains(self) -> None:
        # All 11 built-in tools declare explicit yiDomain
        self.assertEqual(len(jira_mod.conn._mcp_tools), 11)
        for tname, spec in jira_mod.conn._mcp_tools.items():
            dom = (spec.to_mcp_wire().get("annotations") or {}).get("yiDomain")
            self.assertTrue(isinstance(dom, str) and dom.strip(), f"{tname} missing explicit yiDomain")

        # Connector-owned domain resolver maps upstream Jira MCP tools accurately
        expected = {
            "jira_get_issue": "issue",
            "jira_transition_issue": "issue",
            "jira_search": "issue",
            "jira_get_project_issues": "issue",
            "jira_get_all_projects": "project",
            "jira_get_agile_boards": "board",
            "jira_get_board_issues": "board",
            "jira_get_sprints_from_board": "sprint",
            "jira_create_sprint": "sprint",
            "jira_link_to_epic": "epic",
            "jira_add_comment": "comment",
            "jira_add_worklog": "worklog",
            "jira_create_version": "version",
            "jira_download_attachments": "attachment",
            "jira_get_issue_images": "attachment",
            "jira_create_issue_link": "link",
            "jira_get_user_profile": "user",
            "jira_search_fields": "field",
        }
        for name, dom in expected.items():
            self.assertEqual(jira_mod.resolve_jira_tool_domain(name), dom, f"{name} -> {dom}")

    def test_wave1_jira_regressions_burst_asc_shutdown_opener_partial_save_xok_and_action(self) -> None:
        # 1) JIRA-03: _OPENER_CACHE is locked and strictly bounded to 16 entries
        with tempfile.TemporaryDirectory() as tmpdir:
            jira_mod._OPENER_CACHE.clear()
            with patch.object(jira_mod, "_build_ssl_context", return_value=jira_mod.ssl.create_default_context()):
                for i in range(22):
                    ca_file = Path(tmpdir) / f"ca_{i}.pem"
                    ca_file.write_text("dummy", encoding="utf-8")
                    jira_mod._get_opener(str(ca_file))
                self.assertLessEqual(len(jira_mod._OPENER_CACHE), 16)
            jira_mod._OPENER_CACHE.clear()

        # 2) JIRA-04 (POSIX os.X_OK check in _check_config)
        if os.name != "nt":
            cloud_state = MockJiraState(mode="cloud")
            with MockJiraServer(cloud_state) as srv, tempfile.TemporaryDirectory() as tmpdir:
                non_exec = Path(tmpdir) / "non_exec_mcp.sh"
                non_exec.write_text("#!/bin/sh\necho hi\n", encoding="utf-8")
                os.chmod(non_exec, 0o644)
                code_nx, res_nx = jira_mod._check_config(
                    {
                        "baseUrl": srv.base_url,
                        "authMode": "cloud_basic",
                        "email": "bot@example.com",
                        "apiToken": "cloud-secret-token",
                        "mcpMode": "external",
                        "externalMcpCommand": str(non_exec),
                    }
                )
                self.assertEqual(code_nx, 1)
                self.assertFalse(res_nx["ok"])
                self.assertIn("not executable", res_nx["error"].lower())

        # 3) JIRA-01, JIRA-02, JIRA-03 (try/finally save), JIRA-04 (outbox action)
        state = MockJiraState(mode="cloud", page_size=15)
        state.respect_order_by_updated = True
        state.add_issue(
            "PROJ-0",
            summary="Baseline seed",
            status="Open",
            updated="2026-12-22T01:00:00.000+0000",
        )

        with MockJiraServer(state) as srv:
            cfg = jira_mod.JiraConfig.from_dict(
                {
                    "baseUrl": srv.base_url,
                    "authMode": "cloud_basic",
                    "email": "bot@example.com",
                    "apiToken": "cloud-secret-token",
                    "projects": "PROJ",
                    "maxIssuesPerPoll": 30,
                }
            )
            client = jira_mod.JiraClient(config=cfg)
            kv_store: Dict[str, str] = {}
            pushed: List[Dict[str, Any]] = []

            async def _fake_kv_get(k: str) -> Optional[str]:
                return kv_store.get(k)

            async def _fake_kv_set(k: str, v: Optional[str]) -> None:
                if v is None:
                    kv_store.pop(k, None)
                else:
                    kv_store[k] = v

            async def _fake_push(**kwargs: Any) -> Dict[str, Any]:
                pushed.append(kwargs)
                return {"results": [{"status": "accepted"}]}

            async def _run() -> None:
                # 3a) JIRA-04: Reject unsupported outbox action with permanent OutboxError
                for bad_action in ("update", "react", "delete"):
                    with self.assertRaises(OutboxError) as ctx_act:
                        await jira_mod.handle_outbox(
                            {
                                "action": bad_action,
                                "target": {"threadId": "jira:PROJ-0"},
                                "payload": {"text": "test"},
                            }
                        )
                    self.assertEqual(ctx_act.exception.disposition, "permanent")

                # 3b) JIRA-01: 45 updated issues burst with maxIssuesPerPoll=30 -> 2 polls emit ALL 45!
                poller = jira_mod.JiraPoller(jira_mod.conn, client)
                with (
                    patch.object(jira_mod.conn, "kv_get", side_effect=_fake_kv_get),
                    patch.object(jira_mod.conn, "kv_set", side_effect=_fake_kv_set),
                    patch.object(jira_mod.conn, "push_event", side_effect=_fake_push),
                ):
                    await poller.poll_once(now_ms=1797901200000)  # baseline at 01:00:00Z
                    self.assertEqual(len(pushed), 0)

                    # Add 45 newly updated issues across 01:01..01:45 (in reverse order to prove ASC sorting)
                    for idx in range(45, 0, -1):
                        mm = idx
                        state.add_issue(
                            f"PROJ-{idx}",
                            summary=f"Burst issue #{idx}",
                            status="Open",
                            updated=f"2026-12-22T01:{mm:02d}:00.000+0000",
                        )

                    state.search_requests.clear()
                    em1 = await poller.poll_once(now_ms=1797904000000)
                    self.assertEqual(em1, 30)
                    self.assertTrue(state.search_requests[0]["jql"].endswith("ORDER BY updated ASC"))
                    wm_after_1 = poller.state.last_updated_ms
                    self.assertEqual(
                        wm_after_1,
                        jira_mod.parse_jira_timestamp_ms("2026-12-22T01:30:00.000+0000"),
                    )

                    em2 = await poller.poll_once(now_ms=1797904000000)
                    self.assertEqual(em2, 15)
                    emitted_keys = {ev["meta"]["issueKey"] for ev in pushed}
                    self.assertEqual(len(pushed), 45)
                    self.assertEqual(emitted_keys, {f"PROJ-{i}" for i in range(1, 46)})

                # 3c) JIRA-03: Mid-batch push_event failure still saves issue #1's state via finally
                pushed.clear()
                kv_store.clear()
                state_partial = MockJiraState(mode="cloud", page_size=10)
                state_partial.respect_order_by_updated = True
                state_partial.add_issue("PROJ-10", summary="Base", updated="2026-12-22T02:00:00.000+0000")
                with MockJiraServer(state_partial) as srv_p:
                    cfg_p = jira_mod.JiraConfig.from_dict(
                        {
                            "baseUrl": srv_p.base_url,
                            "authMode": "cloud_basic",
                            "email": "bot@example.com",
                            "apiToken": "cloud-secret-token",
                            "projects": "PROJ",
                        }
                    )
                    poller_p = jira_mod.JiraPoller(jira_mod.conn, jira_mod.JiraClient(config=cfg_p))
                    with (
                        patch.object(jira_mod.conn, "kv_get", side_effect=_fake_kv_get),
                        patch.object(jira_mod.conn, "kv_set", side_effect=_fake_kv_set),
                        patch.object(jira_mod.conn, "push_event", side_effect=_fake_push),
                    ):
                        await poller_p.poll_once(now_ms=1797904800000)
                        for idx in (1, 2, 3):
                            state_partial.add_issue(
                                f"PROJ-2{idx}",
                                summary=f"Partial {idx}",
                                updated=f"2026-12-22T02:0{idx}:00.000+0000",
                            )
                        calls = {"n": 0}

                        async def _flaky_push(**kwargs: Any) -> Dict[str, Any]:
                            calls["n"] += 1
                            if calls["n"] == 2:
                                raise RuntimeError("transient push failure on issue 2")
                            pushed.append(kwargs)
                            return {"results": [{"status": "accepted"}]}

                        with patch.object(jira_mod.conn, "push_event", side_effect=_flaky_push):
                            with self.assertRaises(RuntimeError):
                                await poller_p.poll_once(now_ms=1797905100000)

                        # Issue #1 MUST be persisted in KV despite issue #2 failing!
                        saved_state = jira_mod.JiraPollState.from_json(kv_store.get(jira_mod.STATE_KV_KEY))
                        self.assertIsNotNone(saved_state.get_issue("PROJ-21"))
                        self.assertIsNone(saved_state.get_issue("PROJ-22"))

                # 3d) JIRA-02: _poll_task spawned via conn._spawn_task and @conn.on_shutdown cleans up
                self.assertTrue(jira_mod.conn._shutdown_handlers, "Expected @conn.on_shutdown registered")
                close_called = {"n": 0}

                async def _mock_bridge_close() -> None:
                    close_called["n"] += 1

                async def _idle_poll() -> None:
                    await asyncio.sleep(60.0)

                jira_mod._poll_task = None
                with (
                    patch.object(jira_mod.conn, "config", {
                        "baseUrl": srv.base_url,
                        "authMode": "cloud_basic",
                        "email": "bot@example.com",
                        "apiToken": "cloud-secret-token",
                    }),
                    patch.object(jira_mod, "jira_poll_loop", side_effect=_idle_poll),
                    patch.object(jira_mod.bridge_manager, "start_background"),
                    patch.object(jira_mod.bridge_manager, "close", side_effect=_mock_bridge_close),
                ):
                    await jira_mod.on_ready()
                    spawned = jira_mod._poll_task
                    assert spawned is not None
                    self.assertIn(spawned, jira_mod.conn._bg_tasks)
                    for cb in list(jira_mod.conn._shutdown_handlers):
                        await cb()
                    self.assertTrue(spawned.done())
                    self.assertIsNone(jira_mod._poll_task)
                    self.assertEqual(close_called["n"], 1)

            asyncio.run(_run())


if __name__ == "__main__":
    unittest.main()
