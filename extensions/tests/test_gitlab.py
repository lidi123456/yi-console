#!/usr/bin/env python3
"""Unit and local mock GitLab REST v4 E2E test suite for the official GitLab YCP connector."""

from __future__ import annotations

import asyncio
import contextlib
import importlib.util
import json
import os
import re
import subprocess
import sys
import tempfile
import threading
import unittest
import urllib.error
import urllib.parse
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple
from unittest.mock import AsyncMock, patch

ROOT = Path(__file__).resolve().parents[1]
SDK_DIR = ROOT / "sdks" / "python"
GITLAB_DIR = ROOT / "connectors" / "gitlab"

if str(SDK_DIR) not in sys.path:
    sys.path.insert(0, str(SDK_DIR))

from yi_connector import OutboxError  # noqa: E402


def _load_gitlab_module():
    spec = importlib.util.spec_from_file_location("gitlab_connector_main", GITLAB_DIR / "main.py")
    assert spec and spec.loader
    mod = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = mod
    spec.loader.exec_module(mod)
    return mod


gitlab_mod = _load_gitlab_module()


class MockGitLabState:
    """Mutable fixture state backing the local mock GitLab REST v4 HTTP server."""

    def __init__(self, *, token: str = "glpat-test-secret-token", prefix: str = "/gitlab") -> None:
        self.token = token
        self.prefix = prefix.rstrip("/")
        self.api_prefix = f"{self.prefix}/api/v4"
        self.lock = threading.Lock()
        self.requests: List[Dict[str, Any]] = []
        self.redirect_target_hits: List[Dict[str, Any]] = []

        # Optional per-path queued HTTP error injections: {raw_path_suffix: [(status, headers, body), ...]}
        self.injected_errors: Dict[str, List[Tuple[int, Dict[str, str], Any]]] = {}

        self.user: Dict[str, Any] = {
            "id": 99,
            "username": "bot_user",
            "name": "Yi Bot",
            "state": "active",
        }
        self.projects: Dict[str, Dict[str, Any]] = {
            "org/sub/repo": {
                "id": 101,
                "path_with_namespace": "org/sub/repo",
                "name": "repo",
                "description": "Nested subgroup repository",
                "default_branch": "main",
                "visibility": "private",
                "web_url": "https://git.corp.local/gitlab/org/sub/repo",
                "last_activity_at": "2026-05-01T10:00:00Z",
            },
            "team/other": {
                "id": 102,
                "path_with_namespace": "team/other",
                "name": "other",
                "description": "Another project",
                "default_branch": "main",
                "visibility": "internal",
                "web_url": "https://git.corp.local/gitlab/team/other",
                "last_activity_at": "2026-04-28T08:00:00Z",
            },
        }
        self.todos_etag: str = '"todos-etag-v1"'
        self.todos: List[Dict[str, Any]] = [
            {
                "id": 201,
                "action_name": "assigned",
                "target_type": "Issue",
                "body": "Initial historical todo",
                "state": "pending",
                "created_at": "2026-05-01T09:00:00Z",
                "target_url": "https://git.corp.local/gitlab/org/sub/repo/-/issues/10",
                "author": {"id": 10, "username": "alice", "name": "Alice"},
                "project": {"id": 101, "path_with_namespace": "org/sub/repo"},
                "target": {"id": 1000, "iid": 10, "title": "Historical issue"},
            }
        ]
        self.mrs: Dict[str, Dict[int, Dict[str, Any]]] = {
            "org/sub/repo": {
                1: {
                    "id": 1001,
                    "iid": 1,
                    "title": "Add GitLab connector",
                    "description": "Implements YCP v1.0 GitLab integration.",
                    "state": "opened",
                    "draft": False,
                    "author": {"id": 10, "username": "alice", "name": "Alice"},
                    "source_branch": "feat/gitlab",
                    "target_branch": "main",
                    "merge_status": "can_be_merged",
                    "detailed_merge_status": "mergeable",
                    "labels": ["connector", "backend"],
                    "created_at": "2026-05-01T08:00:00Z",
                    "updated_at": "2026-05-01T10:00:00Z",
                    "web_url": "https://git.corp.local/gitlab/org/sub/repo/-/merge_requests/1",
                },
                2: {
                    "id": 1002,
                    "iid": 2,
                    "title": "Untouched older MR",
                    "description": "Should not be queried for notes when unchanged.",
                    "state": "opened",
                    "draft": False,
                    "author": {"id": 11, "username": "bob", "name": "Bob"},
                    "source_branch": "fix/old",
                    "target_branch": "main",
                    "merge_status": "can_be_merged",
                    "detailed_merge_status": "mergeable",
                    "labels": [],
                    "created_at": "2026-05-01T07:00:00Z",
                    "updated_at": "2026-05-01T09:30:00Z",
                    "web_url": "https://git.corp.local/gitlab/org/sub/repo/-/merge_requests/2",
                },
            }
        }
        self.mr_changes: Dict[Tuple[str, int], List[Dict[str, Any]]] = {
            ("org/sub/repo", 1): [
                {
                    "old_path": "src/a.py",
                    "new_path": "src/a.py",
                    "new_file": False,
                    "renamed_file": False,
                    "deleted_file": False,
                    "diff": "@@ -1,2 +1,4 @@\n+" + ("x" * 600) + "\n",
                },
                {
                    "old_path": "src/b.py",
                    "new_path": "src/b.py",
                    "new_file": True,
                    "renamed_file": False,
                    "deleted_file": False,
                    "diff": "@@ -0,0 +1,2 @@\n+" + ("y" * 600) + "\n",
                },
            ]
        }
        self.mr_notes: Dict[Tuple[str, int], List[Dict[str, Any]]] = {
            ("org/sub/repo", 1): [
                {
                    "id": 3001,
                    "body": "Baseline MR comment before connector started",
                    "author": {"id": 10, "username": "alice", "name": "Alice"},
                    "created_at": "2026-05-01T09:50:00Z",
                    "system": False,
                }
            ],
            ("org/sub/repo", 2): [
                {
                    "id": 3002,
                    "body": "Old MR 2 comment",
                    "author": {"id": 11, "username": "bob", "name": "Bob"},
                    "created_at": "2026-05-01T09:20:00Z",
                    "system": False,
                }
            ],
        }
        self.issues: Dict[str, Dict[int, Dict[str, Any]]] = {
            "org/sub/repo": {
                10: {
                    "id": 2010,
                    "iid": 10,
                    "title": "Historical issue",
                    "description": "Track production bug.",
                    "state": "opened",
                    "author": {"id": 10, "username": "alice", "name": "Alice"},
                    "assignees": [{"id": 11, "username": "bob", "name": "Bob"}],
                    "labels": ["bug"],
                    "created_at": "2026-05-01T08:00:00Z",
                    "updated_at": "2026-05-01T10:00:00Z",
                    "web_url": "https://git.corp.local/gitlab/org/sub/repo/-/issues/10",
                }
            }
        }
        self.issue_notes: Dict[Tuple[str, int], List[Dict[str, Any]]] = {
            ("org/sub/repo", 10): [
                {
                    "id": 4001,
                    "body": "Old baseline issue note",
                    "author": {"id": 11, "username": "bob", "name": "Bob"},
                    "created_at": "2026-05-01T09:40:00Z",
                    "system": False,
                }
            ]
        }
        self.pipelines: Dict[str, Dict[int, Dict[str, Any]]] = {
            "org/sub/repo": {
                500: {
                    "id": 500,
                    "status": "failed",
                    "ref": "main",
                    "sha": "1111111122222222333333334444444455555555",
                    "source": "push",
                    "duration": 120,
                    "created_at": "2026-05-01T09:00:00Z",
                    "updated_at": "2026-05-01T09:10:00Z",
                    "web_url": "https://git.corp.local/gitlab/org/sub/repo/-/pipelines/500",
                }
            }
        }
        self.pipeline_jobs: Dict[Tuple[str, int], List[Dict[str, Any]]] = {
            ("org/sub/repo", 500): [
                {
                    "id": 9001,
                    "name": "old_job",
                    "stage": "test",
                    "status": "failed",
                    "failure_reason": "script_failure",
                    "allow_failure": False,
                    "duration": 45.2,
                    "web_url": "https://git.corp.local/gitlab/org/sub/repo/-/jobs/9001",
                }
            ]
        }
        self.posted_notes: List[Dict[str, Any]] = []
        self.posted_commit_comments: List[Dict[str, Any]] = []
        self.job_traces: Dict[Tuple[str, int], bytes] = {
            ("org/sub/repo", 9001): b"Running tests...\nERROR: assertion failed in test_auth.py\n",
        }
        self.support_job_trace_range: bool = False
        self.trace_range_headers: List[Optional[str]] = []
        self.native_mcp_token: str = "glft-native-mcp-secret-9999"
        self.mcp_requests: List[Dict[str, Any]] = []
        self._next_id = 8000

    def next_id(self) -> int:
        self._next_id += 1
        return self._next_id

    def resolve_project(self, encoded_proj: str) -> Optional[str]:
        decoded = urllib.parse.unquote(encoded_proj)
        if decoded in self.projects:
            return decoded
        for path, obj in self.projects.items():
            if str(obj.get("id")) == decoded:
                return path
        return None


def _start_mock_gitlab_server(state: MockGitLabState) -> Tuple[ThreadingHTTPServer, str]:
    class _Handler(BaseHTTPRequestHandler):
        def log_message(self, fmt: str, *args: Any) -> None:
            return

        def _send_json(
            self,
            code: int,
            payload: Any,
            headers: Optional[Dict[str, str]] = None,
        ) -> None:
            raw = json.dumps(payload).encode("utf-8") if payload is not None else b""
            self.send_response(code)
            if payload is not None:
                self.send_header("Content-Type", "application/json; charset=utf-8")
            self.send_header("Content-Length", str(len(raw)))
            if headers:
                for k, v in headers.items():
                    self.send_header(k, v)
            self.end_headers()
            if raw:
                self.wfile.write(raw)

        def _handle(self, method: str) -> None:
            parsed = urllib.parse.urlsplit(self.path)
            raw_path = parsed.path
            qs = urllib.parse.parse_qs(parsed.query)
            length = int(self.headers.get("Content-Length") or "0")
            raw_body = self.rfile.read(length) if length > 0 else b""
            json_body: Any = None
            if raw_body:
                try:
                    json_body = json.loads(raw_body.decode("utf-8"))
                except Exception:
                    json_body = raw_body.decode("utf-8", errors="replace")

            with state.lock:
                # Special redirect target path to prove NoRedirectHandler never leaks token.
                if raw_path == "/redirect-target":
                    state.redirect_target_hits.append(
                        {"token": self.headers.get("PRIVATE-TOKEN"), "path": raw_path}
                    )
                    self._send_json(200, {"leaked": True})
                    return

                state.requests.append(
                    {
                        "method": method,
                        "raw_path": raw_path,
                        "query": qs,
                        "token": self.headers.get("PRIVATE-TOKEN"),
                        "if_none_match": self.headers.get("If-None-Match"),
                        "body": json_body,
                    }
                )

                if not raw_path.startswith(state.api_prefix):
                    self._send_json(404, {"message": f"Not under API prefix {state.api_prefix}"})
                    return
                subpath = raw_path[len(state.api_prefix) :]

                # GitLab 18.x native Streamable HTTP MCP endpoint: <baseUrl>/api/v4/mcp
                if subpath == "/mcp":
                    auth_hdr = self.headers.get("Authorization") or ""
                    priv_hdr = self.headers.get("PRIVATE-TOKEN")
                    state.mcp_requests.append(
                        {
                            "method": method,
                            "authorization": auth_hdr,
                            "private_token": priv_hdr,
                            "session_id": self.headers.get("Mcp-Session-Id"),
                            "body": json_body,
                        }
                    )
                    if auth_hdr != f"Bearer {state.native_mcp_token}":
                        self._send_json(403, {"error": "insufficient_scope", "message": "403 Forbidden: mcp scope required"})
                        return
                    if method == "DELETE":
                        self.send_response(204)
                        self.end_headers()
                        return
                    if not isinstance(json_body, dict):
                        self._send_json(400, {"jsonrpc": "2.0", "id": None, "error": {"code": -32600, "message": "Invalid Request"}})
                        return
                    rid = json_body.get("id")
                    rpc_method = json_body.get("method")
                    if rid is None:
                        self.send_response(202)
                        self.end_headers()
                        return
                    if rpc_method == "initialize":
                        self._send_json(
                            200,
                            {
                                "jsonrpc": "2.0",
                                "id": rid,
                                "result": {
                                    "protocolVersion": "2025-06-18",
                                    "capabilities": {"tools": {}},
                                    "serverInfo": {"name": "gitlab-native-mock", "version": "18.4.0"},
                                },
                            },
                            headers={"Mcp-Session-Id": "native-sess-1"},
                        )
                        return
                    if rpc_method == "tools/list":
                        self._send_json(
                            200,
                            {
                                "jsonrpc": "2.0",
                                "id": rid,
                                "result": {
                                    "tools": [
                                        {
                                            "name": "native_whoami",
                                            "description": "Return authenticated GitLab native MCP user.",
                                            "inputSchema": {"type": "object", "properties": {}},
                                            "annotations": {"readOnlyHint": True},
                                        }
                                    ]
                                },
                            },
                        )
                        return
                    if rpc_method == "tools/call":
                        call_params = json_body.get("params") or {}
                        tname = call_params.get("name")
                        if tname == "native_whoami":
                            self._send_json(
                                200,
                                {
                                    "jsonrpc": "2.0",
                                    "id": rid,
                                    "result": {
                                        "content": [
                                            {
                                                "type": "text",
                                                "text": json.dumps({"user": state.user["username"], "native": True}),
                                            }
                                        ],
                                        "isError": False,
                                    },
                                },
                            )
                            return
                        self._send_json(
                            200,
                            {"jsonrpc": "2.0", "id": rid, "error": {"code": -32601, "message": f"Unknown tool: {tname}"}},
                        )
                        return
                    self._send_json(
                        200,
                        {"jsonrpc": "2.0", "id": rid, "error": {"code": -32601, "message": f"Unknown method: {rpc_method}"}},
                    )
                    return

                if subpath == "/redirect-test":
                    port = self.server.server_address[1]
                    self.send_response(302)
                    self.send_header("Location", f"http://127.0.0.1:{port}/redirect-target")
                    self.end_headers()
                    return

                # Check auth token.
                got_token = self.headers.get("PRIVATE-TOKEN")
                if got_token != state.token:
                    self._send_json(401, {"message": "401 Unauthorized"})
                    return

                # Injected one-shot error simulation (e.g. 429 Retry-After, 503).
                inj_queue = state.injected_errors.get(subpath)
                if inj_queue:
                    err_code, err_hdrs, err_body = inj_queue.pop(0)
                    self._send_json(err_code, err_body, headers=err_hdrs)
                    return

                # GET /user
                if method == "GET" and subpath == "/user":
                    self._send_json(200, state.user)
                    return

                # GET /todos (with ETag / 304)
                if method == "GET" and subpath == "/todos":
                    inm = self.headers.get("If-None-Match")
                    if inm and inm == state.todos_etag:
                        self.send_response(304)
                        self.send_header("ETag", state.todos_etag)
                        self.end_headers()
                        return
                    per_page = int((qs.get("per_page") or ["25"])[0])
                    items = sorted(state.todos, key=lambda t: t["created_at"], reverse=True)[:per_page]
                    self._send_json(200, items, headers={"ETag": state.todos_etag})
                    return

                # GET /projects
                if method == "GET" and subpath == "/projects":
                    search = (qs.get("search") or [""])[0].lower()
                    per_page = int((qs.get("per_page") or ["20"])[0])
                    items = [
                        p
                        for p in state.projects.values()
                        if not search or search in p["path_with_namespace"].lower() or search in p["name"].lower()
                    ]
                    self._send_json(200, items[:per_page])
                    return

                # Project-scoped endpoints: /projects/<encoded_proj>/...
                m_proj = re.match(r"^/projects/([^/]+)(/.*)?$", subpath)
                if not m_proj:
                    self._send_json(404, {"message": f"Unknown endpoint: {subpath}"})
                    return

                enc_proj = m_proj.group(1)
                rest = m_proj.group(2) or ""
                proj_path = state.resolve_project(enc_proj)
                if proj_path is None:
                    self._send_json(404, {"message": "404 Project Not Found"})
                    return

                # GET /projects/:id
                if method == "GET" and rest == "":
                    self._send_json(200, state.projects[proj_path])
                    return

                # GET/POST /projects/:id/merge_requests
                if rest == "/merge_requests":
                    if method == "GET":
                        state_filter = (qs.get("state") or ["all"])[0]
                        updated_after = (qs.get("updated_after") or [""])[0]
                        sort_dir = (qs.get("sort") or ["desc"])[0].lower()
                        per_page = int((qs.get("per_page") or ["25"])[0])
                        mrs = list(state.mrs.get(proj_path, {}).values())
                        if state_filter != "all":
                            mrs = [m for m in mrs if m.get("state") == state_filter]
                        if updated_after:
                            # Mimic real GitLab inclusive >= updated_after filter.
                            mrs = [
                                m
                                for m in mrs
                                if (gitlab_mod.compare_iso(m.get("updated_at"), updated_after) or -1) >= 0
                            ]
                        mrs.sort(
                            key=lambda m: (m.get("updated_at") or "", int(m.get("iid") or 0)),
                            reverse=(sort_dir != "asc"),
                        )
                        self._send_json(200, mrs[:per_page])
                        return
                    if method == "POST":
                        body = json_body if isinstance(json_body, dict) else {}
                        title = str(body.get("title") or "")
                        new_iid = max(state.mrs.get(proj_path, {}).keys(), default=0) + 1
                        mr_obj = {
                            "id": state.next_id(),
                            "iid": new_iid,
                            "title": title,
                            "description": str(body.get("description") or ""),
                            "state": "opened",
                            "draft": title.lower().startswith("draft:"),
                            "author": state.user,
                            "source_branch": body.get("source_branch"),
                            "target_branch": body.get("target_branch"),
                            "created_at": "2026-05-01T12:00:00Z",
                            "updated_at": "2026-05-01T12:00:00Z",
                            "web_url": f"https://git.corp.local/gitlab/{proj_path}/-/merge_requests/{new_iid}",
                        }
                        state.mrs.setdefault(proj_path, {})[new_iid] = mr_obj
                        self._send_json(201, mr_obj)
                        return

                # /projects/:id/merge_requests/:iid/...
                m_mr = re.match(r"^/merge_requests/(\d+)(/.*)?$", rest)
                if m_mr:
                    iid = int(m_mr.group(1))
                    mr_rest = m_mr.group(2) or ""
                    mr = state.mrs.get(proj_path, {}).get(iid)
                    if mr is None:
                        self._send_json(404, {"message": "404 Merge Request Not Found"})
                        return
                    if method == "GET" and mr_rest == "":
                        self._send_json(200, mr)
                        return
                    if method == "GET" and mr_rest == "/changes":
                        out = dict(mr)
                        out["changes"] = list(state.mr_changes.get((proj_path, iid), []))
                        self._send_json(200, out)
                        return
                    if mr_rest == "/notes":
                        if method == "GET":
                            self._serve_paginated_notes(state.mr_notes.get((proj_path, iid), []), qs)
                            return
                        if method == "POST":
                            nid = state.next_id()
                            note = {
                                "id": nid,
                                "body": str((json_body or {}).get("body") or ""),
                                "author": state.user,
                                "created_at": "2026-05-01T12:00:00Z",
                                "system": False,
                            }
                            state.mr_notes.setdefault((proj_path, iid), []).append(note)
                            state.posted_notes.append(
                                {"kind": "mr", "project": proj_path, "iid": iid, "discussion_id": None, "body": note["body"], "id": nid}
                            )
                            self._send_json(201, note)
                            return
                    m_disc = re.match(r"^/discussions/([^/]+)/notes$", mr_rest)
                    if method == "POST" and m_disc:
                        disc_id = m_disc.group(1)
                        nid = state.next_id()
                        note = {
                            "id": nid,
                            "body": str((json_body or {}).get("body") or ""),
                            "author": state.user,
                            "discussion_id": disc_id,
                            "created_at": "2026-05-01T12:00:00Z",
                            "system": False,
                        }
                        state.mr_notes.setdefault((proj_path, iid), []).append(note)
                        state.posted_notes.append(
                            {"kind": "mr", "project": proj_path, "iid": iid, "discussion_id": disc_id, "body": note["body"], "id": nid}
                        )
                        self._send_json(201, note)
                        return

                # GET /projects/:id/issues
                if method == "GET" and rest == "/issues":
                    state_filter = (qs.get("state") or ["all"])[0]
                    labels_filter = (qs.get("labels") or [""])[0]
                    assignee_filter = (qs.get("assignee_username") or [""])[0].lower()
                    search_filter = (qs.get("search") or [""])[0].lower()
                    updated_after = (qs.get("updated_after") or [""])[0]
                    sort_dir = (qs.get("sort") or ["desc"])[0].lower()
                    per_page = int((qs.get("per_page") or ["25"])[0])
                    issues = list(state.issues.get(proj_path, {}).values())
                    if state_filter != "all":
                        issues = [i for i in issues if i.get("state") == state_filter]
                    if labels_filter:
                        req_labels = {x.strip() for x in labels_filter.split(",") if x.strip()}
                        issues = [i for i in issues if req_labels.issubset(set(i.get("labels") or []))]
                    if assignee_filter:
                        issues = [
                            i
                            for i in issues
                            if any(
                                str(a.get("username") or "").lower() == assignee_filter
                                for a in (i.get("assignees") or [])
                                if isinstance(a, dict)
                            )
                        ]
                    if search_filter:
                        issues = [
                            i
                            for i in issues
                            if search_filter in str(i.get("title") or "").lower()
                            or search_filter in str(i.get("description") or "").lower()
                        ]
                    if updated_after:
                        issues = [
                            i
                            for i in issues
                            if (gitlab_mod.compare_iso(i.get("updated_at"), updated_after) or -1) >= 0
                        ]
                    issues.sort(
                        key=lambda i: (i.get("updated_at") or "", int(i.get("iid") or 0)),
                        reverse=(sort_dir != "asc"),
                    )
                    self._send_json(200, issues[:per_page])
                    return

                # /projects/:id/issues/:iid/...
                m_issue = re.match(r"^/issues/(\d+)(/.*)?$", rest)
                if m_issue:
                    iid = int(m_issue.group(1))
                    iss_rest = m_issue.group(2) or ""
                    issue = state.issues.get(proj_path, {}).get(iid)
                    if issue is None:
                        self._send_json(404, {"message": "404 Issue Not Found"})
                        return
                    if method == "GET" and iss_rest == "":
                        self._send_json(200, issue)
                        return
                    if iss_rest == "/notes":
                        if method == "GET":
                            self._serve_paginated_notes(state.issue_notes.get((proj_path, iid), []), qs)
                            return
                        if method == "POST":
                            nid = state.next_id()
                            note = {
                                "id": nid,
                                "body": str((json_body or {}).get("body") or ""),
                                "author": state.user,
                                "created_at": "2026-05-01T12:00:00Z",
                                "system": False,
                            }
                            state.issue_notes.setdefault((proj_path, iid), []).append(note)
                            state.posted_notes.append(
                                {"kind": "issue", "project": proj_path, "iid": iid, "discussion_id": None, "body": note["body"], "id": nid}
                            )
                            self._send_json(201, note)
                            return
                    m_idisc = re.match(r"^/discussions/([^/]+)/notes$", iss_rest)
                    if method == "POST" and m_idisc:
                        disc_id = m_idisc.group(1)
                        nid = state.next_id()
                        note = {
                            "id": nid,
                            "body": str((json_body or {}).get("body") or ""),
                            "author": state.user,
                            "discussion_id": disc_id,
                            "created_at": "2026-05-01T12:00:00Z",
                            "system": False,
                        }
                        state.issue_notes.setdefault((proj_path, iid), []).append(note)
                        state.posted_notes.append(
                            {"kind": "issue", "project": proj_path, "iid": iid, "discussion_id": disc_id, "body": note["body"], "id": nid}
                        )
                        self._send_json(201, note)
                        return

                # GET /projects/:id/pipelines
                if method == "GET" and rest == "/pipelines":
                    status_filter = (qs.get("status") or [""])[0]
                    ref_filter = (qs.get("ref") or [""])[0]
                    updated_after = (qs.get("updated_after") or [""])[0]
                    sort_dir = (qs.get("sort") or ["desc"])[0].lower()
                    per_page = int((qs.get("per_page") or ["25"])[0])
                    pipes = list(state.pipelines.get(proj_path, {}).values())
                    if status_filter:
                        pipes = [p for p in pipes if p.get("status") == status_filter]
                    if ref_filter:
                        pipes = [p for p in pipes if p.get("ref") == ref_filter]
                    if updated_after:
                        pipes = [
                            p
                            for p in pipes
                            if (gitlab_mod.compare_iso(p.get("updated_at"), updated_after) or -1) >= 0
                        ]
                    pipes.sort(
                        key=lambda p: (p.get("updated_at") or "", int(p.get("id") or 0)),
                        reverse=(sort_dir != "asc"),
                    )
                    self._send_json(200, pipes[:per_page])
                    return

                # GET /projects/:id/jobs/:job_id/trace
                m_trace = re.match(r"^/jobs/(\d+)/trace$", rest)
                if method == "GET" and m_trace:
                    job_id = int(m_trace.group(1))
                    trace_bytes = state.job_traces.get((proj_path, job_id))
                    if trace_bytes is None:
                        self._send_json(404, {"message": "404 Job Not Found"})
                        return
                    range_hdr = self.headers.get("Range")
                    state.trace_range_headers.append(range_hdr)
                    if state.support_job_trace_range and range_hdr:
                        total = len(trace_bytes)
                        m_suf = re.match(r"^bytes=-(\d+)$", range_hdr.strip())
                        m_abs = re.match(r"^bytes=(\d+)-(\d*)$", range_hdr.strip())
                        if total == 0:
                            self.send_response(416)
                            self.send_header("Content-Range", "bytes */0")
                            self.send_header("Content-Length", "0")
                            self.end_headers()
                            return
                        if m_suf:
                            n = int(m_suf.group(1))
                            start = max(0, total - n)
                            end = total - 1
                            part = trace_bytes[start : end + 1]
                            self.send_response(206)
                            self.send_header("Content-Type", "text/plain; charset=utf-8")
                            self.send_header("Content-Range", f"bytes {start}-{end}/{total}")
                            self.send_header("Content-Length", str(len(part)))
                            self.end_headers()
                            self.wfile.write(part)
                            return
                        if m_abs:
                            start = int(m_abs.group(1))
                            end = int(m_abs.group(2)) if m_abs.group(2) else (total - 1)
                            if start >= total or end < start:
                                self.send_response(416)
                                self.send_header("Content-Range", f"bytes */{total}")
                                self.send_header("Content-Length", "0")
                                self.end_headers()
                                return
                            end = min(end, total - 1)
                            part = trace_bytes[start : end + 1]
                            self.send_response(206)
                            self.send_header("Content-Type", "text/plain; charset=utf-8")
                            self.send_header("Content-Range", f"bytes {start}-{end}/{total}")
                            self.send_header("Content-Length", str(len(part)))
                            self.end_headers()
                            self.wfile.write(part)
                            return
                    self.send_response(200)
                    self.send_header("Content-Type", "text/plain; charset=utf-8")
                    self.send_header("Content-Length", str(len(trace_bytes)))
                    self.end_headers()
                    self.wfile.write(trace_bytes)
                    return

                # /projects/:id/pipelines/:pid(/jobs)
                m_pipe = re.match(r"^/pipelines/(\d+)(/jobs)?$", rest)
                if method == "GET" and m_pipe:
                    pid = int(m_pipe.group(1))
                    is_jobs = bool(m_pipe.group(2))
                    pipe = state.pipelines.get(proj_path, {}).get(pid)
                    if pipe is None:
                        self._send_json(404, {"message": "404 Pipeline Not Found"})
                        return
                    if not is_jobs:
                        self._send_json(200, pipe)
                        return
                    scopes = qs.get("scope[]") or []
                    page = max(1, int((qs.get("page") or ["1"])[0]))
                    per_page = max(1, int((qs.get("per_page") or ["50"])[0]))
                    jobs = list(state.pipeline_jobs.get((proj_path, pid), []))
                    if scopes:
                        jobs = [j for j in jobs if j.get("status") in scopes]
                    start = (page - 1) * per_page
                    chunk = jobs[start : start + per_page]
                    next_page = str(page + 1) if (start + per_page) < len(jobs) else ""
                    self._send_json(200, chunk, headers={"X-Next-Page": next_page})
                    return

                # POST /projects/:id/repository/commits/:sha/comments
                m_commit = re.match(r"^/repository/commits/([0-9a-fA-F]{7,64})/comments$", rest)
                if method == "POST" and m_commit:
                    sha = m_commit.group(1)
                    note_txt = str((json_body or {}).get("note") or "")
                    state.posted_commit_comments.append(
                        {"project": proj_path, "sha": sha, "note": note_txt}
                    )
                    self._send_json(201, {"note": note_txt, "author": state.user})
                    return

                self._send_json(404, {"message": f"Unhandled path: {rest}"})

        def _serve_paginated_notes(self, notes: List[Dict[str, Any]], qs: Dict[str, List[str]]) -> None:
            sort_dir = (qs.get("sort") or ["asc"])[0].lower()
            page = max(1, int((qs.get("page") or ["1"])[0]))
            per_page = max(1, int((qs.get("per_page") or ["25"])[0]))
            ordered = sorted(notes, key=lambda n: n.get("created_at") or "", reverse=(sort_dir == "desc"))
            start = (page - 1) * per_page
            chunk = ordered[start : start + per_page]
            next_page = str(page + 1) if (start + per_page) < len(ordered) else ""
            self._send_json(200, chunk, headers={"X-Next-Page": next_page})

        def do_GET(self) -> None:
            self._handle("GET")

        def do_POST(self) -> None:
            self._handle("POST")

        def do_DELETE(self) -> None:
            self._handle("DELETE")

    srv = ThreadingHTTPServer(("127.0.0.1", 0), _Handler)
    t = threading.Thread(target=srv.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True)
    t.start()
    port = srv.server_address[1]
    base_url = f"http://127.0.0.1:{port}{state.prefix}"
    return srv, base_url


class TestGitLabManifestAndHardening(unittest.TestCase):
    def test_manifest_schema_and_english_only_code(self):
        manifest_text = (GITLAB_DIR / "manifest.json").read_text(encoding="utf-8")
        main_text = (GITLAB_DIR / "main.py").read_text(encoding="utf-8")
        test_text = Path(__file__).read_text(encoding="utf-8")
        cjk_re = re.compile(r"[\u4e00-\u9fff]")
        self.assertIsNone(cjk_re.search(main_text), "main.py must contain zero Chinese characters")
        self.assertIsNone(cjk_re.search(test_text), "test_gitlab.py must contain zero Chinese characters")

        manifest = json.loads(manifest_text)
        # Base manifest fields (outside explicit i18n / x-i18n overlays) must remain canonical English.
        base_manifest = json.loads(manifest_text)
        base_manifest.pop("i18n", None)
        for prop in base_manifest.get("configSchema", {}).get("properties", {}).values():
            if isinstance(prop, dict):
                prop.pop("x-i18n", None)
        self.assertIsNone(
            cjk_re.search(json.dumps(base_manifest, ensure_ascii=False)),
            "base manifest.json fields must contain zero Chinese characters",
        )
        self.assertEqual(manifest["id"], "gitlab")
        self.assertEqual(manifest["name"], "GitLab")
        self.assertEqual(manifest["version"], "1.0.0")
        self.assertEqual(manifest["category"], "developer")
        self.assertEqual(manifest["icon"], "gitlab")
        self.assertEqual(manifest["group"], "gitlab")
        self.assertEqual(manifest["groupName"], "GitLab")
        self.assertEqual(manifest["language"], "python")
        self.assertEqual(manifest["command"], ["python3", "main.py"])
        self.assertEqual(manifest["capabilities"], ["inbox", "outbox", "mcp", "resources.context"])
        self.assertEqual(manifest["setup"]["authType"], "credentials")
        self.assertTrue(manifest["setup"]["recommended"])
        self.assertEqual(len(manifest["setup"]["steps"]), 3)

        schema = manifest["configSchema"]
        self.assertEqual(schema["required"], ["baseUrl", "token"])
        props = schema["properties"]
        self.assertTrue(props["token"]["x-secret"])
        self.assertFalse(bool(props["projects"].get("x-advanced")))
        for adv in (
            "watchTodos",
            "watchComments",
            "watchPipelines",
            "pollIntervalSec",
            "maxItemsPerPoll",
            "caBundlePath",
            "mcpMode",
            "mcpToken",
            "externalMcpCommand",
            "externalMcpArgs",
            "externalMcpToolsets",
            "externalMcpDeniedToolsRegex",
        ):
            self.assertTrue(props[adv].get("x-advanced"), f"{adv} must have x-advanced: true")

        self.assertEqual(props["mcpMode"]["enum"], ["builtin", "external", "native"])
        self.assertEqual(props["mcpMode"]["default"], "builtin")
        self.assertTrue(props["mcpToken"]["x-secret"])
        self.assertEqual(props["externalMcpArgs"]["type"], "string")
        self.assertEqual(props["externalMcpToolsets"]["default"], "core,pipelines")

    def test_base_url_validation_and_subpaths(self):
        self.assertEqual(gitlab_mod.validate_gitlab_base_url("https://gitlab.com"), "https://gitlab.com")
        self.assertEqual(gitlab_mod.validate_gitlab_base_url("https://gitlab.com/"), "https://gitlab.com")
        self.assertEqual(
            gitlab_mod.validate_gitlab_base_url("https://git.corp.local/gitlab/"),
            "https://git.corp.local/gitlab",
        )
        self.assertEqual(
            gitlab_mod.validate_gitlab_base_url("https://git.corp.local/gitlab/api/v4/"),
            "https://git.corp.local/gitlab",
        )
        self.assertEqual(
            gitlab_mod.validate_gitlab_base_url("http://127.0.0.1:8080/gitlab"),
            "http://127.0.0.1:8080/gitlab",
        )
        self.assertEqual(
            gitlab_mod.validate_gitlab_base_url("http://localhost:8080"),
            "http://localhost:8080",
        )
        self.assertEqual(
            gitlab_mod.validate_gitlab_base_url("http://[::1]:8080/sub"),
            "http://[::1]:8080/sub",
        )

        for bad in (
            "",
            "http://gitlab.com",
            "http://git.corp.local/gitlab",
            "ftp://gitlab.com",
            "file:///etc/passwd",
            "https://user:pass@gitlab.com",
            "https://gitlab.com?private_token=secret",
            "https://gitlab.com/#fragment",
            "https://gitlab.com/;param=1",
            "https://gitlab.com/../secret",
            "https://gitlab.com//double",
            "https://",
        ):
            with self.assertRaises(ValueError, msg=f"Should reject {bad!r}"):
                gitlab_mod.validate_gitlab_base_url(bad)

    def test_project_encoding_clamping_redaction_and_ca_check(self):
        self.assertEqual(gitlab_mod.encode_project("org/team/sub/repo"), "org%2Fteam%2Fsub%2Frepo")
        self.assertEqual(gitlab_mod.encode_project("/org/sub/repo/"), "org%2Fsub%2Frepo")
        self.assertEqual(gitlab_mod.encode_project("42"), "42")
        for bad_proj in ("", "../escape", "org//repo", "org/repo?x=1", "org/repo#frag", "org/repo name"):
            with self.assertRaises(ValueError):
                gitlab_mod.encode_project(bad_proj)

        cfg_low = gitlab_mod.GitLabConfig.from_dict(
            {"baseUrl": "https://gitlab.com", "token": "t", "pollIntervalSec": 1, "maxItemsPerPoll": 0}
        )
        self.assertEqual(cfg_low.poll_interval_sec, 10)
        self.assertEqual(cfg_low.max_items_per_poll, 1)

        cfg_high = gitlab_mod.GitLabConfig.from_dict(
            {"baseUrl": "https://gitlab.com", "token": "t", "pollIntervalSec": 99999, "maxItemsPerPoll": 500}
        )
        self.assertEqual(cfg_high.poll_interval_sec, 3600)
        self.assertEqual(cfg_high.max_items_per_poll, 100)

        leaked = (
            "Error hitting https://git.corp.local/api/v4/user?private_token=abc&x=1 "
            "with glpat-super.secret_12345 glcbt-abc.123456 glft-feed.987654 glagent-xyz.456789 and my-raw-tok"
        )
        redacted = gitlab_mod.redact_sensitive(leaked, ("my-raw-tok",))
        self.assertNotIn("private_token=abc", redacted)
        self.assertNotIn("glpat-super.secret_12345", redacted)
        self.assertNotIn("glcbt-abc.123456", redacted)
        self.assertNotIn("glft-feed.987654", redacted)
        self.assertNotIn("glagent-xyz.456789", redacted)
        self.assertNotIn("my-raw-tok", redacted)
        self.assertIn("?<redacted>", redacted)

        with self.assertRaises(ValueError):
            gitlab_mod._build_ssl_context("/nonexistent/path/to/ca.pem")

        with tempfile.TemporaryDirectory() as tmpdir:
            bad_pem = Path(tmpdir) / "corrupt.pem"
            bad_pem.write_text("NOT A VALID PEM CERTIFICATE", encoding="utf-8")
            with self.assertRaises(ValueError) as pem_ctx:
                gitlab_mod._build_ssl_context(str(bad_pem))
            self.assertIn("Invalid or unreadable custom CA bundle", str(pem_ctx.exception))

    def test_bounded_kv_state_lru_under_32kib(self):
        st = gitlab_mod.PollState()
        for i in range(2000):
            st.mark_todo_seen(f"todo-{i}-" + ("a" * 30))
            st.mark_note_seen(f"note-{i}-" + ("b" * 40))
            st.mark_pipeline_seen(f"pipe-{i}-" + ("c" * 30))
        for i in range(150):
            st.set_cursor(
                f"mr:org/deep/subgroup/project-{i}-" + ("z" * 80),
                f"2026-05-01T10:{i % 60:02d}:00Z",
                boundary_ids=list(range(1, 40)),
                set_baseline_if_missing=True,
            )
            st.set_etag(f"etag-{i}", f'"etag-value-{i}-' + ("e" * 120) + '"')

        serialized = st.to_json()
        byte_len = len(serialized.encode("utf-8"))
        self.assertLessEqual(byte_len, gitlab_mod.MAX_KV_STATE_BYTES)
        self.assertLess(byte_len, 32 * 1024)

        # Verify LRU keeps the most recent IDs and newest cursor while dropping oldest entries.
        restored = gitlab_mod.PollState.from_json(serialized)
        self.assertTrue(restored.is_todo_seen("todo-1999-" + ("a" * 30)))
        self.assertFalse(restored.is_todo_seen("todo-0-" + ("a" * 30)))
        self.assertTrue(restored.is_note_seen("note-1999-" + ("b" * 40)))
        self.assertFalse(restored.is_note_seen("note-0-" + ("b" * 40)))
        self.assertTrue(restored.is_pipeline_seen("pipe-1999-" + ("c" * 30)))
        self.assertFalse(restored.is_pipeline_seen("pipe-0-" + ("c" * 30)))
        self.assertIn("mr:org/deep/subgroup/project-149-" + ("z" * 80), restored.updated_after)
        self.assertNotIn("mr:org/deep/subgroup/project-0-" + ("z" * 80), restored.updated_after)


class TestGitLabMockServerE2E(unittest.TestCase):
    def setUp(self) -> None:
        self.mock_state = MockGitLabState(token="glpat-e2e-token-98765", prefix="/gitlab")
        self.server, self.base_url = _start_mock_gitlab_server(self.mock_state)
        self._orig_config = dict(gitlab_mod.conn.config)
        gitlab_mod.reset_runtime_for_tests()
        gitlab_mod.conn.config = {
            "baseUrl": self.base_url,
            "token": self.mock_state.token,
            "projects": "org/sub/repo",
            "watchTodos": True,
            "watchComments": True,
            "watchPipelines": True,
            "pollIntervalSec": 30,
            "maxItemsPerPoll": 25,
        }

    def tearDown(self) -> None:
        gitlab_mod.conn.config = self._orig_config
        gitlab_mod.reset_runtime_for_tests()
        self.server.shutdown()
        self.server.server_close()

    def test_redirect_302_is_rejected_without_leaking_token(self):
        client = gitlab_mod.GitLabClient(config_override=gitlab_mod.conn.config)

        async def _run():
            with self.assertRaises(gitlab_mod.GitLabHttpError) as ctx:
                await client.get_json("/redirect-test")
            self.assertEqual(ctx.exception.status_code, 302)

        asyncio.run(_run())
        self.assertEqual(self.mock_state.redirect_target_hits, [])

    def test_check_config_variants_and_cli_subprocess(self):
        # 1. Valid config with sub-path + nested subgroup project
        code, res = gitlab_mod.check_config_result(
            {"baseUrl": self.base_url, "token": self.mock_state.token, "projects": "org/sub/repo"}
        )
        self.assertEqual(code, 0)
        self.assertTrue(res["ok"])
        self.assertIn("Authenticated as @bot_user", res["detail"])

        # 2. Valid config without projects
        code2, res2 = gitlab_mod.check_config_result(
            {"baseUrl": self.base_url, "token": self.mock_state.token}
        )
        self.assertEqual(code2, 0)
        self.assertEqual(res2, {"ok": True, "detail": "Authenticated as @bot_user"})

        # 3. Bad token -> 401 fail & token redacted
        bad_tok = "glpat-wrong-token-12345"
        code3, res3 = gitlab_mod.check_config_result({"baseUrl": self.base_url, "token": bad_tok})
        self.assertEqual(code3, 1)
        self.assertFalse(res3["ok"])
        self.assertIn("401", res3["error"])
        self.assertNotIn(bad_tok, res3["error"])

        # 4. Missing project -> 404 fail
        code4, res4 = gitlab_mod.check_config_result(
            {"baseUrl": self.base_url, "token": self.mock_state.token, "projects": "org/does-not-exist"}
        )
        self.assertEqual(code4, 1)
        self.assertFalse(res4["ok"])
        self.assertIn("404", res4["error"])

        # 5. Bad baseUrl (remote http)
        code5, res5 = gitlab_mod.check_config_result(
            {"baseUrl": "http://git.corp.local/gitlab", "token": self.mock_state.token}
        )
        self.assertEqual(code5, 1)
        self.assertFalse(res5["ok"])
        self.assertIn("https://", res5["error"])

        # 6. Real subprocess `--check-config` CLI execution
        env = dict(os.environ)
        env["YCP_CONFIG_JSON"] = json.dumps(
            {"baseUrl": self.base_url, "token": self.mock_state.token, "projects": "org/sub/repo"}
        )
        proc = subprocess.run(
            [sys.executable, str(GITLAB_DIR / "main.py"), "--check-config"],
            env=env,
            capture_output=True,
            text=True,
            timeout=15,
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        cli_out = json.loads(proc.stdout.strip())
        self.assertTrue(cli_out["ok"])
        self.assertIn("Authenticated as @bot_user", cli_out["detail"])

    def test_baseline_and_incremental_anti_n_plus_1_polling(self):
        async def _run():
            kv_store: Dict[str, str] = {}
            pushed: List[Dict[str, Any]] = []

            fake_conn = gitlab_mod.YcpConnector(name="gitlab-test")

            async def fake_kv_get(key: str) -> Optional[str]:
                return kv_store.get(key)

            async def fake_kv_set(key: str, val: Optional[str]) -> None:
                if val is None:
                    kv_store.pop(key, None)
                else:
                    kv_store[key] = val

            async def fake_push_event(**kwargs: Any) -> Dict[str, Any]:
                pushed.append(kwargs)
                return {"results": [{"status": "accepted"}]}

            fake_conn.kv_get = fake_kv_get  # type: ignore[method-assign]
            fake_conn.kv_set = fake_kv_set  # type: ignore[method-assign]
            fake_conn.push_event = fake_push_event  # type: ignore[method-assign]

            client = gitlab_mod.GitLabClient(config_override=gitlab_mod.conn.config)
            poller = gitlab_mod.GitLabPoller(fake_conn, client)

            # ---- Poll 1: Baseline sync ----
            stats1 = await poller.poll_once()
            self.assertEqual(stats1["todosEmitted"], 0)
            self.assertEqual(stats1["commentsEmitted"], 0)
            self.assertEqual(stats1["pipelinesEmitted"], 0)
            self.assertEqual(pushed, [])
            self.assertEqual(poller.self_user_id, 99)
            self.assertEqual(poller.self_username, "bot_user")
            self.assertIn(gitlab_mod.KV_STATE_KEY, kv_store)
            self.assertLess(len(kv_store[gitlab_mod.KV_STATE_KEY].encode("utf-8")), 32 * 1024)

            # Verify ZERO /notes requests were made during baseline and nested subgroup was URL-encoded!
            note_reqs_1 = [r for r in self.mock_state.requests if r["raw_path"].endswith("/notes")]
            self.assertEqual(note_reqs_1, [])
            self.assertTrue(
                any("/projects/org%2Fsub%2Frepo/merge_requests" in r["raw_path"] for r in self.mock_state.requests)
            )

            # ---- Poll 2: Idle repeat poll (ETag 304 + zero /notes calls) ----
            self.mock_state.requests.clear()
            stats2 = await poller.poll_once()
            self.assertEqual(stats2["todosEmitted"], 0)
            self.assertEqual(stats2["commentsEmitted"], 0)
            self.assertEqual(stats2["pipelinesEmitted"], 0)
            self.assertEqual(pushed, [])

            todo_reqs_2 = [r for r in self.mock_state.requests if r["raw_path"].endswith("/todos")]
            self.assertEqual(len(todo_reqs_2), 1)
            self.assertEqual(todo_reqs_2[0]["if_none_match"], '"todos-etag-v1"')
            note_reqs_2 = [r for r in self.mock_state.requests if r["raw_path"].endswith("/notes")]
            self.assertEqual(note_reqs_2, [], "Idle poll must not fetch /notes for unchanged items")
            mr_list_reqs_2 = [
                r for r in self.mock_state.requests if r["raw_path"].endswith("/merge_requests")
            ]
            self.assertIn("updated_after", mr_list_reqs_2[0]["query"])

            # ---- Poll 3: Incremental new Todo, MR discussion comment (plus self & system notes), Issue comment, Failed Pipeline ----
            with self.mock_state.lock:
                self.mock_state.todos_etag = '"todos-etag-v2"'
                self.mock_state.todos.append(
                    {
                        "id": 202,
                        "action_name": "review_requested",
                        "target_type": "MergeRequest",
                        "body": "Please review MR !2",
                        "state": "pending",
                        "created_at": "2026-05-01T10:05:00Z",
                        "target_url": "https://git.corp.local/gitlab/org/sub/repo/-/merge_requests/2",
                        "author": {"id": 11, "username": "bob", "name": "Bob"},
                        "project": {"id": 101, "path_with_namespace": "org/sub/repo"},
                        "target": {"id": 1002, "iid": 2, "title": "Untouched older MR"},
                    }
                )
                # Update ONLY MR #1 (leave MR #2 untouched to prove anti-N+1!)
                self.mock_state.mrs["org/sub/repo"][1]["updated_at"] = "2026-05-01T10:06:00Z"
                self.mock_state.mr_notes[("org/sub/repo", 1)].extend(
                    [
                        {
                            "id": 3010,
                            "body": "added 1 commit",
                            "author": {"id": 10, "username": "alice", "name": "Alice"},
                            "created_at": "2026-05-01T10:05:10Z",
                            "system": True,
                        },
                        {
                            "id": 3011,
                            "body": "Automated self reply that must be filtered out",
                            "author": {"id": 99, "username": "bot_user", "name": "Yi Bot"},
                            "created_at": "2026-05-01T10:05:20Z",
                            "system": False,
                        },
                        {
                            "id": 3012,
                            "body": "Hey @bot_user please inspect this diff thread!",
                            "author": {"id": 10, "username": "alice", "name": "Alice"},
                            "discussion_id": "disc_mr1_abc",
                            "created_at": "2026-05-01T10:06:00Z",
                            "system": False,
                        },
                    ]
                )
                # Update Issue #10 with a new comment
                self.mock_state.issues["org/sub/repo"][10]["updated_at"] = "2026-05-01T10:07:00Z"
                self.mock_state.issue_notes[("org/sub/repo", 10)].append(
                    {
                        "id": 4010,
                        "body": "Reproduced on staging environment.",
                        "author": {"id": 11, "username": "bob", "name": "Bob"},
                        "created_at": "2026-05-01T10:07:00Z",
                        "system": False,
                    }
                )
                # Add a newly failed pipeline #501
                self.mock_state.pipelines["org/sub/repo"][501] = {
                    "id": 501,
                    "status": "failed",
                    "ref": "feat/gitlab",
                    "sha": "abcdef1234567890abcdef1234567890abcdef12",
                    "source": "merge_request_event",
                    "duration": 64,
                    "created_at": "2026-05-01T10:08:00Z",
                    "updated_at": "2026-05-01T10:08:30Z",
                    "web_url": "https://git.corp.local/gitlab/org/sub/repo/-/pipelines/501",
                }
                self.mock_state.pipeline_jobs[("org/sub/repo", 501)] = [
                    {
                        "id": 9101,
                        "name": "unit_tests",
                        "stage": "test",
                        "status": "failed",
                        "failure_reason": "script_failure",
                        "allow_failure": False,
                        "duration": 22.0,
                        "web_url": "https://git.corp.local/gitlab/org/sub/repo/-/jobs/9101",
                    },
                    {
                        "id": 9102,
                        "name": "lint",
                        "stage": "lint",
                        "status": "failed",
                        "failure_reason": "script_failure",
                        "allow_failure": False,
                        "duration": 5.0,
                        "web_url": "https://git.corp.local/gitlab/org/sub/repo/-/jobs/9102",
                    },
                    {
                        "id": 9103,
                        "name": "build",
                        "stage": "build",
                        "status": "success",
                        "failure_reason": None,
                        "allow_failure": False,
                        "duration": 30.0,
                        "web_url": "https://git.corp.local/gitlab/org/sub/repo/-/jobs/9103",
                    },
                ]

            self.mock_state.requests.clear()
            stats3 = await poller.poll_once()
            self.assertEqual(stats3["todosEmitted"], 1)
            self.assertEqual(stats3["commentsEmitted"], 2)  # 1 MR note + 1 Issue note (self + system skipped!)
            self.assertEqual(stats3["pipelinesEmitted"], 1)
            self.assertEqual(len(pushed), 4)

            # Anti-N+1 proof: MR #1 notes fetched, MR #2 notes NEVER fetched!
            mr_note_paths = [r["raw_path"] for r in self.mock_state.requests if "/merge_requests/" in r["raw_path"] and r["raw_path"].endswith("/notes")]
            self.assertEqual(mr_note_paths, ["/gitlab/api/v4/projects/org%2Fsub%2Frepo/merge_requests/1/notes"])

            by_type = {ev["event_type"]: ev for ev in pushed}

            # Todo event
            todo_ev = by_type["gitlab.todo.review_requested"]
            self.assertTrue(todo_ev["addressed"])
            self.assertTrue(todo_ev["is_thread_scoped"])
            self.assertEqual(todo_ev["thread_id"], "gitlab:org%2Fsub%2Frepo:mr:2")
            self.assertEqual(todo_ev["channel_id"], "org/sub/repo")

            # MR discussion comment event (self & system filtered!)
            mr_ev = by_type["gitlab.mr.comment"]
            self.assertEqual(mr_ev["thread_id"], "gitlab:org%2Fsub%2Frepo:mr:1")
            self.assertTrue(mr_ev["is_thread_scoped"])
            self.assertEqual(mr_ev["channel_id"], "org/sub/repo")
            self.assertEqual(mr_ev["reply_to_id"], "disc_mr1_abc")
            self.assertEqual(mr_ev["meta"]["discussion_id"], "disc_mr1_abc")
            self.assertTrue(mr_ev["addressed"])
            self.assertIn("inspect this diff thread", mr_ev["text"])

            # Issue comment event
            issue_ev = by_type["gitlab.issue.comment"]
            self.assertEqual(issue_ev["thread_id"], "gitlab:org%2Fsub%2Frepo:issue:10")
            self.assertTrue(issue_ev["is_thread_scoped"])
            self.assertEqual(issue_ev["channel_id"], "org/sub/repo")
            self.assertIn("Reproduced on staging", issue_ev["text"])

            # Failed pipeline event
            pipe_ev = by_type["gitlab.pipeline.failed"]
            self.assertEqual(pipe_ev["thread_id"], "gitlab:org%2Fsub%2Frepo:pipeline:501")
            self.assertTrue(pipe_ev["is_thread_scoped"])
            self.assertEqual(pipe_ev["priority"], "high")
            self.assertEqual(pipe_ev["meta"]["severity"], "high")
            self.assertEqual(pipe_ev["meta"]["failedJobs"], ["unit_tests", "lint"])
            self.assertIn("unit_tests, lint", pipe_ev["text"])

            # ---- Poll 4: Repeat poll emits zero duplicates ----
            pushed.clear()
            self.mock_state.requests.clear()
            stats4 = await poller.poll_once()
            self.assertEqual(stats4["todosEmitted"], 0)
            self.assertEqual(stats4["commentsEmitted"], 0)
            self.assertEqual(stats4["pipelinesEmitted"], 0)
            self.assertEqual(pushed, [])
            self.assertEqual([r for r in self.mock_state.requests if r["raw_path"].endswith("/notes")], [])

        asyncio.run(_run())

    def test_rate_limit_429_retry_after_backoff_on_read(self):
        self.mock_state.injected_errors["/user"] = [
            (429, {"Retry-After": "3"}, {"message": "Too many requests"})
        ]
        client = gitlab_mod.GitLabClient(config_override=gitlab_mod.conn.config)
        sleeps: List[float] = []

        async def fake_sleep(sec: float) -> None:
            sleeps.append(sec)

        async def _run():
            with patch.object(gitlab_mod.asyncio, "sleep", new=AsyncMock(side_effect=fake_sleep)):
                resp = await client.get_json("/user")
                self.assertEqual(resp.data["username"], "bot_user")

        asyncio.run(_run())
        self.assertEqual(sleeps, [3.0])

    def test_on_outbox_replies_and_error_dispositions(self):
        async def _run():
            # 1. Reply to MR note
            ext1 = await gitlab_mod.handle_outbox(
                {
                    "action": "reply",
                    "target": {"threadId": "gitlab:org%2Fsub%2Frepo:mr:1"},
                    "payload": {"text": "Looks good to me!"},
                }
            )
            self.assertTrue(ext1)
            self.assertEqual(self.mock_state.posted_notes[-1]["kind"], "mr")
            self.assertIsNone(self.mock_state.posted_notes[-1]["discussion_id"])
            self.assertEqual(self.mock_state.posted_notes[-1]["body"], "Looks good to me!")

            # 2. Reply to MR discussion via target.replyToId
            ext2 = await gitlab_mod.handle_outbox(
                {
                    "action": "reply",
                    "target": {
                        "threadId": "gitlab:org%2Fsub%2Frepo:mr:1",
                        "replyToId": "disc_mr1_abc",
                    },
                    "payload": {"text": "Fixed in latest commit."},
                }
            )
            self.assertTrue(ext2)
            self.assertEqual(self.mock_state.posted_notes[-1]["discussion_id"], "disc_mr1_abc")

            # 3. Reply to MR discussion via payload.meta.discussion_id
            ext3 = await gitlab_mod.handle_outbox(
                {
                    "action": "reply",
                    "target": {"threadId": "gitlab:org%2Fsub%2Frepo:mr:1"},
                    "payload": {"text": "Resolving thread.", "meta": {"discussion_id": "disc_meta_99"}},
                }
            )
            self.assertTrue(ext3)
            self.assertEqual(self.mock_state.posted_notes[-1]["discussion_id"], "disc_meta_99")

            # 4. Reply to Issue note
            ext4 = await gitlab_mod.handle_outbox(
                {
                    "action": "reply",
                    "target": {"threadId": "gitlab:org%2Fsub%2Frepo:issue:10"},
                    "payload": {"text": "Investigating this issue."},
                }
            )
            self.assertTrue(ext4)
            self.assertEqual(self.mock_state.posted_notes[-1]["kind"], "issue")
            self.assertEqual(self.mock_state.posted_notes[-1]["iid"], 10)

            # 5. Reply to Commit comment
            ext5 = await gitlab_mod.handle_outbox(
                {
                    "action": "reply",
                    "target": {"threadId": "gitlab:org%2Fsub%2Frepo:commit:deadbeef"},
                    "payload": {"text": "CI failed on this commit."},
                }
            )
            self.assertTrue(ext5)
            self.assertEqual(self.mock_state.posted_commit_comments[-1]["sha"], "deadbeef")

            # 6. 429 -> OutboxError(retryable, retry_after_sec=17)
            self.mock_state.injected_errors["/projects/org%2Fsub%2Frepo/merge_requests/1/notes"] = [
                (429, {"Retry-After": "17"}, {"message": "Rate limit exceeded"})
            ]
            with self.assertRaises(OutboxError) as ctx_429:
                await gitlab_mod.handle_outbox(
                    {
                        "action": "reply",
                        "target": {"threadId": "gitlab:org%2Fsub%2Frepo:mr:1"},
                        "payload": {"text": "Rate limited reply"},
                    }
                )
            self.assertEqual(ctx_429.exception.disposition, "retryable")
            self.assertEqual(ctx_429.exception.retry_after_sec, 17)

            # 7. 503 -> OutboxError(retryable)
            self.mock_state.injected_errors["/projects/org%2Fsub%2Frepo/merge_requests/1/notes"] = [
                (503, {}, {"message": "Service unavailable"})
            ]
            with self.assertRaises(OutboxError) as ctx_503:
                await gitlab_mod.handle_outbox(
                    {
                        "action": "reply",
                        "target": {"threadId": "gitlab:org%2Fsub%2Frepo:mr:1"},
                        "payload": {"text": "Transient error"},
                    }
                )
            self.assertEqual(ctx_503.exception.disposition, "retryable")

            # 8. 401 / 403 / 404 -> OutboxError(permanent)
            for err_code in (401, 403):
                self.mock_state.injected_errors["/projects/org%2Fsub%2Frepo/merge_requests/1/notes"] = [
                    (err_code, {}, {"message": f"HTTP {err_code} denied"})
                ]
                with self.assertRaises(OutboxError) as ctx_auth:
                    await gitlab_mod.handle_outbox(
                        {
                            "action": "reply",
                            "target": {"threadId": "gitlab:org%2Fsub%2Frepo:mr:1"},
                            "payload": {"text": "Unauthorized reply"},
                        }
                    )
                self.assertEqual(ctx_auth.exception.disposition, "permanent")

            with self.assertRaises(OutboxError) as ctx_404:
                await gitlab_mod.handle_outbox(
                    {
                        "action": "reply",
                        "target": {"threadId": "gitlab:org%2Fsub%2Frepo:mr:9999"},
                        "payload": {"text": "Missing MR"},
                    }
                )
            self.assertEqual(ctx_404.exception.disposition, "permanent")

            # 9. Verify YcpConnector forwards OutboxError disposition + retryAfterSec to outbox/nack
            nacks: List[Dict[str, Any]] = []

            async def fake_nack(outbox_id, lease_token, error, disposition="retryable", retry_after_sec=None):
                nacks.append(
                    {
                        "outboxId": outbox_id,
                        "disposition": disposition,
                        "retryAfterSec": retry_after_sec,
                    }
                )
                return {"ok": True}

            with patch.object(gitlab_mod.conn, "outbox_nack", new=AsyncMock(side_effect=fake_nack)):
                self.mock_state.injected_errors["/projects/org%2Fsub%2Frepo/merge_requests/1/notes"] = [
                    (429, {"Retry-After": "23"}, {"message": "Slow down"})
                ]
                await gitlab_mod.conn._handle_outbox_deliver(
                    {
                        "outboxId": "ob_429",
                        "leaseToken": "lease_1",
                        "action": "reply",
                        "target": {"threadId": "gitlab:org%2Fsub%2Frepo:mr:1"},
                        "payload": {"text": "Retry me"},
                    }
                )
                await gitlab_mod.conn._handle_outbox_deliver(
                    {
                        "outboxId": "ob_404",
                        "leaseToken": "lease_2",
                        "action": "reply",
                        "target": {"threadId": "gitlab:org%2Fsub%2Frepo:mr:9999"},
                        "payload": {"text": "Permanent fail"},
                    }
                )
            self.assertEqual(
                nacks,
                [
                    {"outboxId": "ob_429", "disposition": "retryable", "retryAfterSec": 23},
                    {"outboxId": "ob_404", "disposition": "permanent", "retryAfterSec": None},
                ],
            )

            # 10. Invalid target / pipeline without sha -> OutboxError(permanent)
            for bad_env in (
                {"action": "reply", "target": {"threadId": "invalid-thread"}, "payload": {"text": "hi"}},
                {"action": "reply", "target": {"threadId": "gitlab:org%2Fsub%2Frepo:pipeline:500"}, "payload": {"text": "hi"}},
                {"action": "reply", "target": {"threadId": "gitlab:org%2Fsub%2Frepo:mr:1"}, "payload": {"text": "   "}},
            ):
                with self.assertRaises(OutboxError) as ctx_bad:
                    await gitlab_mod.handle_outbox(bad_env)
                self.assertEqual(ctx_bad.exception.disposition, "permanent")

        asyncio.run(_run())

    def test_context_read_paginated_mr_and_issue(self):
        # Add extra notes to MR #1 to exercise pagination
        self.mock_state.mr_notes[("org/sub/repo", 1)].extend(
            [
                {
                    "id": 3002,
                    "body": "Second note",
                    "author": {"id": 11, "username": "bob", "name": "Bob"},
                    "created_at": "2026-05-01T10:01:00Z",
                    "system": False,
                },
                {
                    "id": 3003,
                    "body": "Third note",
                    "author": {"id": 10, "username": "alice", "name": "Alice"},
                    "created_at": "2026-05-01T10:02:00Z",
                    "system": False,
                },
            ]
        )

        async def _run():
            page1 = await gitlab_mod.handle_context(
                {"threadId": "gitlab:org%2Fsub%2Frepo:mr:1", "limit": 2}
            )
            self.assertEqual(page1["nextCursor"], "2")
            self.assertEqual(len(page1["messages"]), 3)  # Opening MR description + 2 notes
            self.assertIn("Add GitLab connector", page1["messages"][0]["text"])
            self.assertIn("Implements YCP v1.0", page1["messages"][0]["text"])
            self.assertEqual(page1["messages"][1]["id"], "3001")
            self.assertEqual(page1["messages"][2]["id"], "3002")

            page2 = await gitlab_mod.handle_context(
                {"threadId": "gitlab:org%2Fsub%2Frepo:mr:1", "limit": 2, "cursor": "2"}
            )
            self.assertIsNone(page2["nextCursor"])
            self.assertEqual(len(page2["messages"]), 1)
            self.assertEqual(page2["messages"][0]["id"], "3003")

            issue_ctx = await gitlab_mod.handle_context(
                {"threadId": "gitlab:org%2Fsub%2Frepo:issue:10", "limit": 10}
            )
            self.assertIsNone(issue_ctx["nextCursor"])
            self.assertEqual(len(issue_ctx["messages"]), 2)
            self.assertIn("Historical issue", issue_ctx["messages"][0]["text"])
            self.assertEqual(issue_ctx["messages"][1]["text"], "Old baseline issue note")

        asyncio.run(_run())

    def test_all_7_mcp_tools_over_local_mcp_http_server(self):
        async def _run():
            servers = gitlab_mod.conn._collect_mcp_servers()
            self.assertEqual(len(servers), 1)
            mcp_ref = servers[0]
            self.assertEqual(mcp_ref["name"], "gitlab")
            mcp_url = mcp_ref["url"]
            auth_hdr = mcp_ref["headers"]["Authorization"]

            def mcp_rpc(method: str, params: Dict[str, Any], rid: int) -> Dict[str, Any]:
                req = urllib.request.Request(
                    mcp_url,
                    data=json.dumps({"jsonrpc": "2.0", "id": rid, "method": method, "params": params}).encode("utf-8"),
                    headers={"Content-Type": "application/json", "Authorization": auth_hdr},
                    method="POST",
                )
                with urllib.request.urlopen(req, timeout=10) as resp:
                    return json.loads(resp.read().decode("utf-8"))

            try:
                # Verify tools/list exposes all 12 built-in tools with expected readOnly/destructive hints.
                listed = await asyncio.to_thread(mcp_rpc, "tools/list", {}, 1)
                tools_by_name = {t["name"]: t for t in listed["result"]["tools"]}
                expected_tools = {
                    "gitlab_list_projects": (True, False),
                    "gitlab_list_mrs": (True, False),
                    "gitlab_get_mr": (True, False),
                    "gitlab_get_issue": (True, False),
                    "gitlab_get_pipeline_jobs": (True, False),
                    "gitlab_post_comment": (False, False),
                    "gitlab_create_mr": (False, False),
                    "gitlab_get_watch_rules": (True, False),
                    "gitlab_set_watch_rules": (False, False),
                    "gitlab_list_issues": (True, False),
                    "gitlab_list_pipelines": (True, False),
                    "gitlab_get_job_trace": (True, False),
                }
                self.assertEqual(set(tools_by_name.keys()), set(expected_tools.keys()))
                for name, (ro, dest) in expected_tools.items():
                    ann = tools_by_name[name]["annotations"]
                    self.assertEqual(ann["readOnlyHint"], ro, name)
                    self.assertEqual(ann["destructiveHint"], dest, name)

                async def call_tool(name: str, args: Dict[str, Any], rid: int) -> Dict[str, Any]:
                    resp = await asyncio.to_thread(
                        mcp_rpc, "tools/call", {"name": name, "arguments": args}, rid
                    )
                    res = resp["result"]
                    self.assertFalse(res.get("isError"), f"{name} failed: {res}")
                    return json.loads(res["content"][0]["text"])

                # 1. gitlab_list_projects
                r_proj = await call_tool("gitlab_list_projects", {"search": "repo", "limit": 10}, 2)
                self.assertEqual([p["pathWithNamespace"] for p in r_proj["projects"]], ["org/sub/repo"])

                # 2. gitlab_list_mrs
                r_mrs = await call_tool("gitlab_list_mrs", {"project": "org/sub/repo", "state": "opened", "limit": 5}, 3)
                self.assertEqual(len(r_mrs["mergeRequests"]), 2)

                # 3. gitlab_get_mr (verify diff truncation when maxDiffChars=500)
                r_mr = await call_tool(
                    "gitlab_get_mr",
                    {"project": "org/sub/repo", "iid": 1, "maxDiffChars": 500},
                    4,
                )
                self.assertEqual(r_mr["title"], "Add GitLab connector")
                self.assertEqual(r_mr["totalFilesChanged"], 2)
                self.assertTrue(r_mr["changesTruncated"])
                self.assertIn("[diff truncated]", r_mr["changes"][0]["diff"])
                self.assertIn("omitted", r_mr["changes"][1]["diff"])

                # 4. gitlab_get_issue
                r_iss = await call_tool("gitlab_get_issue", {"project": "org/sub/repo", "iid": 10}, 5)
                self.assertEqual(r_iss["title"], "Historical issue")
                self.assertEqual(len(r_iss["notes"]), 1)

                # 5. gitlab_get_pipeline_jobs
                r_pipe = await call_tool(
                    "gitlab_get_pipeline_jobs",
                    {"project": "org/sub/repo", "pipeline_id": 500, "scope": "failed"},
                    6,
                )
                self.assertEqual(r_pipe["pipeline"]["status"], "failed")
                self.assertEqual([j["name"] for j in r_pipe["jobs"]], ["old_job"])

                # 6. gitlab_post_comment (both MR discussion and Issue)
                r_cmt = await call_tool(
                    "gitlab_post_comment",
                    {
                        "project": "org/sub/repo",
                        "target_type": "mr",
                        "iid": 1,
                        "body": "MCP discussion comment",
                        "discussion_id": "disc_mcp_1",
                    },
                    7,
                )
                self.assertTrue(r_cmt["posted"])
                self.assertEqual(r_cmt["discussionId"], "disc_mcp_1")
                self.assertEqual(self.mock_state.posted_notes[-1]["discussion_id"], "disc_mcp_1")

                r_cmt_issue = await call_tool(
                    "gitlab_post_comment",
                    {
                        "project": "org/sub/repo",
                        "target_type": "issue",
                        "iid": 10,
                        "body": "MCP issue comment",
                    },
                    8,
                )
                self.assertTrue(r_cmt_issue["posted"])
                self.assertEqual(self.mock_state.posted_notes[-1]["kind"], "issue")

                # 7. gitlab_create_mr (with draft=True)
                r_create = await call_tool(
                    "gitlab_create_mr",
                    {
                        "project": "org/sub/repo",
                        "source_branch": "feat/new",
                        "target_branch": "main",
                        "title": "New feature MR",
                        "description": "Created via MCP",
                        "draft": True,
                    },
                    9,
                )
                self.assertTrue(r_create["created"])
                self.assertTrue(r_create["draft"])
                self.assertEqual(r_create["title"], "Draft: New feature MR")
                self.assertEqual(r_create["iid"], 3)
            finally:
                if gitlab_mod.conn._local_mcp is not None:
                    mcp = gitlab_mod.conn._local_mcp
                    gitlab_mod.conn._local_mcp = None
                    await asyncio.to_thread(mcp.close)

        asyncio.run(_run())

    def test_todos_baseline_watermark_prevents_prebaseline_flood_and_lru_reemission(self):
        with self.mock_state.lock:
            self.mock_state.todos = [
                {
                    "id": 101,
                    "action_name": "assigned",
                    "target_type": "Issue",
                    "body": "Oldest pre-baseline todo (off page 1 during baseline)",
                    "state": "pending",
                    "created_at": "2026-05-01T08:00:00Z",
                    "target_url": "https://git.corp.local/gitlab/org/sub/repo/-/issues/10",
                    "author": {"id": 10, "username": "alice", "name": "Alice"},
                    "project": {"id": 101, "path_with_namespace": "org/sub/repo"},
                    "target": {"id": 1000, "iid": 10, "title": "Historical issue"},
                },
                {
                    "id": 102,
                    "action_name": "mentioned",
                    "target_type": "Issue",
                    "body": "Second pre-baseline todo",
                    "state": "pending",
                    "created_at": "2026-05-01T08:30:00Z",
                    "target_url": "https://git.corp.local/gitlab/org/sub/repo/-/issues/10",
                    "author": {"id": 10, "username": "alice", "name": "Alice"},
                    "project": {"id": 101, "path_with_namespace": "org/sub/repo"},
                    "target": {"id": 1000, "iid": 10, "title": "Historical issue"},
                },
                {
                    "id": 103,
                    "action_name": "review_requested",
                    "target_type": "MergeRequest",
                    "body": "Newest pre-baseline todo",
                    "state": "pending",
                    "created_at": "2026-05-01T09:00:00Z",
                    "target_url": "https://git.corp.local/gitlab/org/sub/repo/-/merge_requests/1",
                    "author": {"id": 11, "username": "bob", "name": "Bob"},
                    "project": {"id": 101, "path_with_namespace": "org/sub/repo"},
                    "target": {"id": 1001, "iid": 1, "title": "Add GitLab connector"},
                },
            ]

        async def _run():
            kv_store: Dict[str, str] = {}
            pushed: List[Dict[str, Any]] = []
            fake_conn = gitlab_mod.YcpConnector(name="gitlab-todos-test")

            async def fake_kv_get(key: str) -> Optional[str]:
                return kv_store.get(key)

            async def fake_kv_set(key: str, val: Optional[str]) -> None:
                if val is not None:
                    kv_store[key] = val

            async def fake_push_event(**kwargs: Any) -> Dict[str, Any]:
                pushed.append(kwargs)
                return {"results": [{"status": "accepted"}]}

            fake_conn.kv_get = fake_kv_get  # type: ignore[method-assign]
            fake_conn.kv_set = fake_kv_set  # type: ignore[method-assign]
            fake_conn.push_event = fake_push_event  # type: ignore[method-assign]

            cfg = dict(gitlab_mod.conn.config, projects="", maxItemsPerPoll=2)
            poller = gitlab_mod.GitLabPoller(fake_conn, gitlab_mod.GitLabClient(config_override=cfg))

            # Poll 1: baseline fetches only page 1 (#103, #102) and sets watermark 09:00:00Z
            await poller.poll_once()
            self.assertEqual(pushed, [])
            self.assertEqual(poller.state.baseline_at.get("todos"), "2026-05-01T09:00:00Z")

            # Simulate #103 completed (so #101 slides onto page 1), LRU eviction wipes seen_todo_ids,
            # and a single genuinely new Todo #104 arrives at 09:10:00Z.
            poller.state.seen_todo_ids.clear()
            with self.mock_state.lock:
                self.mock_state.todos = [t for t in self.mock_state.todos if t["id"] != 103]
                self.mock_state.todos.append(
                    {
                        "id": 104,
                        "action_name": "mentioned",
                        "target_type": "MergeRequest",
                        "body": "Fresh post-baseline todo",
                        "state": "pending",
                        "created_at": "2026-05-01T09:10:00Z",
                        "target_url": "https://git.corp.local/gitlab/org/sub/repo/-/merge_requests/1",
                        "author": {"id": 10, "username": "alice", "name": "Alice"},
                        "project": {"id": 101, "path_with_namespace": "org/sub/repo"},
                        "target": {"id": 1001, "iid": 1, "title": "Add GitLab connector"},
                    }
                )
                self.mock_state.todos_etag = '"todos-etag-v2"'

            stats = await poller.poll_once()
            self.assertEqual(stats["todosEmitted"], 1)
            self.assertEqual([ev["event_id"] for ev in pushed], ["gitlab:todo:104"])

        asyncio.run(_run())

    def test_poll_once_saves_partial_kv_and_isolates_403_404_while_propagating_401_429(self):
        with self.mock_state.lock:
            self.mock_state.mrs["team/other"] = {
                5: {
                    "id": 5005,
                    "iid": 5,
                    "title": "Team other MR",
                    "description": "",
                    "state": "opened",
                    "draft": False,
                    "author": {"id": 10, "username": "alice", "name": "Alice"},
                    "source_branch": "feat/x",
                    "target_branch": "main",
                    "created_at": "2026-05-01T09:00:00Z",
                    "updated_at": "2026-05-01T10:00:00Z",
                    "web_url": "https://git.corp.local/gitlab/team/other/-/merge_requests/5",
                }
            }
            self.mock_state.mr_notes[("team/other", 5)] = []
            self.mock_state.issues["team/other"] = {}
            self.mock_state.pipelines["team/other"] = {}

        async def _run():
            kv_store: Dict[str, str] = {}
            pushed: List[Dict[str, Any]] = []
            fake_conn = gitlab_mod.YcpConnector(name="gitlab-partial-test")

            async def fake_kv_get(key: str) -> Optional[str]:
                return kv_store.get(key)

            async def fake_kv_set(key: str, val: Optional[str]) -> None:
                if val is not None:
                    kv_store[key] = val

            async def fake_push_event(**kwargs: Any) -> Dict[str, Any]:
                pushed.append(kwargs)
                return {"results": [{"status": "accepted"}]}

            fake_conn.kv_get = fake_kv_get  # type: ignore[method-assign]
            fake_conn.kv_set = fake_kv_set  # type: ignore[method-assign]
            fake_conn.push_event = fake_push_event  # type: ignore[method-assign]

            cfg = dict(
                gitlab_mod.conn.config,
                projects="org/sub/repo,team/other",
                watchTodos=True,
                watchComments=True,
                watchPipelines=True,
            )
            poller = gitlab_mod.GitLabPoller(fake_conn, gitlab_mod.GitLabClient(config_override=cfg))

            # Baseline both projects
            await poller.poll_once()
            self.assertIn("mr:org/sub/repo", poller.state.updated_after)
            self.assertIn("mr:team/other", poller.state.updated_after)

            # 1. Isolate 403/404 on org/sub/repo while team/other still emits its new comment!
            with self.mock_state.lock:
                self.mock_state.injected_errors["/projects/org%2Fsub%2Frepo/merge_requests"] = [
                    (403, {}, {"message": "403 Forbidden"})
                ]
                self.mock_state.injected_errors["/projects/org%2Fsub%2Frepo/pipelines"] = [
                    (404, {}, {"message": "404 Pipelines Disabled"})
                ]
                self.mock_state.mrs["team/other"][5]["updated_at"] = "2026-05-01T10:05:00Z"
                self.mock_state.mr_notes[("team/other", 5)].append(
                    {
                        "id": 7701,
                        "body": "Other project still polled!",
                        "author": {"id": 10, "username": "alice", "name": "Alice"},
                        "created_at": "2026-05-01T10:05:00Z",
                        "system": False,
                    }
                )

            stats = await poller.poll_once()
            self.assertEqual(stats["commentsEmitted"], 1)
            self.assertEqual(pushed[-1]["thread_id"], "gitlab:team%2Fother:mr:5")

            # 2. Partial failure (429 on team/other AFTER org/sub/repo succeeded) STILL saves KV state!
            with self.mock_state.lock:
                self.mock_state.mrs["org/sub/repo"][1]["updated_at"] = "2026-05-01T10:06:00Z"
                self.mock_state.mr_notes[("org/sub/repo", 1)].append(
                    {
                        "id": 7702,
                        "body": "Saved before second project 429",
                        "author": {"id": 10, "username": "alice", "name": "Alice"},
                        "created_at": "2026-05-01T10:06:00Z",
                        "system": False,
                    }
                )
                # Retry-After > max_retry_wait_sec (30s) so 429 propagates immediately without sleeping
                self.mock_state.injected_errors["/projects/team%2Fother/merge_requests"] = [
                    (429, {"Retry-After": "45"}, {"message": "Rate limited"})
                ]

            with self.assertRaises(gitlab_mod.GitLabHttpError) as ctx_429:
                await poller.poll_once()
            self.assertEqual(ctx_429.exception.status_code, 429)

            # Verify KV was persisted despite mid-cycle 429!
            saved = gitlab_mod.PollState.from_json(kv_store[gitlab_mod.KV_STATE_KEY])
            self.assertEqual(saved.updated_after.get("mr:org/sub/repo"), "2026-05-01T10:06:00Z")
            self.assertTrue(saved.is_note_seen("mr:org%2Fsub%2Frepo:1:7702"))

            # 3. 401 propagates immediately
            with self.mock_state.lock:
                self.mock_state.injected_errors["/todos"] = [
                    (401, {}, {"message": "401 Unauthorized"})
                ]
            with self.assertRaises(gitlab_mod.GitLabHttpError) as ctx_401:
                await poller.poll_once()
            self.assertEqual(ctx_401.exception.status_code, 401)

        asyncio.run(_run())

    def test_incremental_sort_asc_burst_and_lru_floor_no_skips_or_reemission(self):
        async def _run():
            kv_store: Dict[str, str] = {}
            pushed: List[Dict[str, Any]] = []
            fake_conn = gitlab_mod.YcpConnector(name="gitlab-burst-test")

            async def fake_kv_get(key: str) -> Optional[str]:
                return kv_store.get(key)

            async def fake_kv_set(key: str, val: Optional[str]) -> None:
                if val is not None:
                    kv_store[key] = val

            async def fake_push_event(**kwargs: Any) -> Dict[str, Any]:
                pushed.append(kwargs)
                return {"results": [{"status": "accepted"}]}

            fake_conn.kv_get = fake_kv_get  # type: ignore[method-assign]
            fake_conn.kv_set = fake_kv_set  # type: ignore[method-assign]
            fake_conn.push_event = fake_push_event  # type: ignore[method-assign]

            cfg = dict(
                gitlab_mod.conn.config,
                watchTodos=False,
                watchComments=True,
                watchPipelines=True,
                maxItemsPerPoll=2,
            )
            poller = gitlab_mod.GitLabPoller(fake_conn, gitlab_mod.GitLabClient(config_override=cfg))

            # Poll 1: baseline uses sort=desc
            self.mock_state.requests.clear()
            await poller.poll_once()
            mr_base_req = next(r for r in self.mock_state.requests if r["raw_path"].endswith("/merge_requests"))
            pipe_base_req = next(r for r in self.mock_state.requests if r["raw_path"].endswith("/pipelines"))
            self.assertEqual(mr_base_req["query"].get("sort"), ["desc"])
            self.assertEqual(pipe_base_req["query"].get("sort"), ["desc"])

            # Inject burst of 3 MR updates + 3 failed pipelines (> maxItemsPerPoll=2)
            with self.mock_state.lock:
                for idx, (iid, ts) in enumerate(
                    [(2, "2026-05-01T10:01:00Z"), (3, "2026-05-01T10:02:00Z"), (4, "2026-05-01T10:03:00Z")],
                    start=1,
                ):
                    self.mock_state.mrs["org/sub/repo"][iid] = {
                        "id": 1100 + iid,
                        "iid": iid,
                        "title": f"Burst MR {iid}",
                        "description": "",
                        "state": "opened",
                        "draft": False,
                        "author": {"id": 10, "username": "alice", "name": "Alice"},
                        "source_branch": f"feat/b{iid}",
                        "target_branch": "main",
                        "created_at": ts,
                        "updated_at": ts,
                        "web_url": f"https://git.corp.local/gitlab/org/sub/repo/-/merge_requests/{iid}",
                    }
                    self.mock_state.mr_notes[("org/sub/repo", iid)] = [
                        {
                            "id": 6000 + iid,
                            "body": f"Burst comment {iid}",
                            "author": {"id": 10, "username": "alice", "name": "Alice"},
                            "created_at": ts,
                            "system": False,
                        }
                    ]
                for pid, ts in [
                    (501, "2026-05-01T10:01:00Z"),
                    (502, "2026-05-01T10:02:00Z"),
                    (503, "2026-05-01T10:03:00Z"),
                ]:
                    self.mock_state.pipelines["org/sub/repo"][pid] = {
                        "id": pid,
                        "status": "failed",
                        "ref": "main",
                        "sha": f"{pid:040d}",
                        "source": "push",
                        "created_at": ts,
                        "updated_at": ts,
                        "web_url": f"https://git.corp.local/gitlab/org/sub/repo/-/pipelines/{pid}",
                    }
                    self.mock_state.pipeline_jobs[("org/sub/repo", pid)] = []

            # Poll 2: incremental uses sort=asc and emits oldest 2 MRs (#2, #3) + oldest 2 pipelines (#501, #502)
            self.mock_state.requests.clear()
            await poller.poll_once()
            mr_inc_req = next(r for r in self.mock_state.requests if r["raw_path"].endswith("/merge_requests"))
            pipe_inc_req = next(r for r in self.mock_state.requests if r["raw_path"].endswith("/pipelines"))
            self.assertEqual(mr_inc_req["query"].get("sort"), ["asc"])
            self.assertEqual(pipe_inc_req["query"].get("sort"), ["asc"])

            emitted_mrs_2 = [ev["meta"]["mrIid"] for ev in pushed if ev["event_type"] == "gitlab.mr.comment"]
            emitted_pipes_2 = [ev["meta"]["pipelineId"] for ev in pushed if ev["event_type"] == "gitlab.pipeline.failed"]
            self.assertEqual(emitted_mrs_2, [2, 3])
            self.assertEqual(emitted_pipes_2, [501, 502])

            # Poll 3: catches the remaining MR (#4) and pipeline (#503) with ZERO skipped updates!
            pushed.clear()
            await poller.poll_once()
            emitted_mrs_3 = [ev["meta"]["mrIid"] for ev in pushed if ev["event_type"] == "gitlab.mr.comment"]
            emitted_pipes_3 = [ev["meta"]["pipelineId"] for ev in pushed if ev["event_type"] == "gitlab.pipeline.failed"]
            self.assertEqual(emitted_mrs_3, [4])
            self.assertEqual(emitted_pipes_3, [503])

            # Advance cursor to 10:10:00Z then simulate LRU eviction of seen_note_ids + seen_pipeline_ids.
            # When MR #4 gets a new note at 10:15:00Z, its old note at 10:03:00Z (<= prev_cursor - 60s = 10:09:00Z)
            # must NOT be re-emitted, and pipeline #503 (at boundary) must NOT be re-emitted!
            poller.state.set_cursor("mr:org/sub/repo", "2026-05-01T10:10:00Z", boundary_ids=[999])
            poller.state.seen_note_ids.clear()
            poller.state.seen_pipeline_ids.clear()
            with self.mock_state.lock:
                self.mock_state.mrs["org/sub/repo"][4]["updated_at"] = "2026-05-01T10:15:00Z"
                self.mock_state.mr_notes[("org/sub/repo", 4)].append(
                    {
                        "id": 6999,
                        "body": "Fresh note after LRU eviction",
                        "author": {"id": 10, "username": "alice", "name": "Alice"},
                        "created_at": "2026-05-01T10:15:00Z",
                        "system": False,
                    }
                )

            pushed.clear()
            await poller.poll_once()
            self.assertEqual(len(pushed), 1)
            self.assertEqual(pushed[0]["event_id"], "gitlab:mr_note:org%2Fsub%2Frepo:4:6999")

        asyncio.run(_run())

    def test_outbox_pipeline_invalid_meta_is_permanent(self):
        async def _run():
            bad_envelopes = [
                {
                    "outboxId": "ob_bad_mr_str",
                    "leaseToken": "l1",
                    "action": "reply",
                    "target": {"threadId": "gitlab:org%2Fsub%2Frepo:pipeline:500"},
                    "payload": {"text": "hi", "meta": {"mrIid": "not-an-int"}},
                },
                {
                    "outboxId": "ob_bad_mr_zero",
                    "leaseToken": "l2",
                    "action": "reply",
                    "target": {"threadId": "gitlab:org%2Fsub%2Frepo:pipeline:500"},
                    "payload": {"text": "hi", "meta": {"mrIid": 0, "mr_iid": 1}},
                },
                {
                    "outboxId": "ob_bad_sha",
                    "leaseToken": "l3",
                    "action": "reply",
                    "target": {"threadId": "gitlab:org%2Fsub%2Frepo:pipeline:500"},
                    "payload": {"text": "hi", "meta": {"sha": "not-hex-!@#"}},
                },
            ]
            nacks: List[Dict[str, Any]] = []

            async def fake_nack(outbox_id, lease_token, error, disposition="retryable", retry_after_sec=None):
                nacks.append({"outboxId": outbox_id, "disposition": disposition})
                return {"ok": True}

            with patch.object(gitlab_mod.conn, "outbox_nack", new=AsyncMock(side_effect=fake_nack)):
                for env in bad_envelopes:
                    await gitlab_mod.conn._handle_outbox_deliver(env)

            self.assertEqual(
                nacks,
                [
                    {"outboxId": "ob_bad_mr_str", "disposition": "permanent"},
                    {"outboxId": "ob_bad_mr_zero", "disposition": "permanent"},
                    {"outboxId": "ob_bad_sha", "disposition": "permanent"},
                ],
            )

        asyncio.run(_run())

    def test_check_config_invalid_pem_and_shared_deadline(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            bad_pem = Path(tmpdir) / "bad.pem"
            bad_pem.write_text("corrupted pem content", encoding="utf-8")
            code, res = gitlab_mod.check_config_result(
                {
                    "baseUrl": self.base_url,
                    "token": self.mock_state.token,
                    "caBundlePath": str(bad_pem),
                }
            )
            self.assertEqual(code, 1)
            self.assertFalse(res["ok"])
            self.assertIn("Invalid or unreadable custom CA bundle", res["error"])
            self.assertNotIn(self.mock_state.token, res["error"])

        # Shared monotonic deadline expires before project check
        ticks = iter([100.0, 100.1, 111.0])
        with patch.object(gitlab_mod.time, "monotonic", side_effect=lambda: next(ticks, 120.0)):
            code_to, res_to = gitlab_mod.check_config_result(
                {
                    "baseUrl": self.base_url,
                    "token": self.mock_state.token,
                    "projects": "org/sub/repo",
                }
            )
        self.assertEqual(code_to, 1)
        self.assertFalse(res_to["ok"])
        self.assertIn("timed out", res_to["error"].lower())

    def test_context_read_pipeline_paginated_only_fetches_pipeline_on_page_1(self):
        with self.mock_state.lock:
            self.mock_state.pipeline_jobs[("org/sub/repo", 500)] = [
                {
                    "id": 9001,
                    "name": "lint",
                    "stage": "lint",
                    "status": "success",
                    "failure_reason": None,
                    "finished_at": "2026-05-01T09:05:00Z",
                    "web_url": "https://git.corp.local/gitlab/org/sub/repo/-/jobs/9001",
                },
                {
                    "id": 9002,
                    "name": "test_a",
                    "stage": "test",
                    "status": "failed",
                    "failure_reason": "script_failure",
                    "finished_at": "2026-05-01T09:08:00Z",
                    "web_url": "https://git.corp.local/gitlab/org/sub/repo/-/jobs/9002",
                },
                {
                    "id": 9003,
                    "name": "test_b",
                    "stage": "test",
                    "status": "failed",
                    "failure_reason": "runner_system_failure",
                    "finished_at": "2026-05-01T09:09:00Z",
                    "web_url": "https://git.corp.local/gitlab/org/sub/repo/-/jobs/9003",
                },
            ]

        async def _run():
            self.mock_state.requests.clear()
            p1 = await gitlab_mod.handle_context(
                {"threadId": "gitlab:org%2Fsub%2Frepo:pipeline:500", "limit": 2}
            )
            self.assertEqual(p1["nextCursor"], "2")
            self.assertEqual(len(p1["messages"]), 3)  # Pipeline summary + 2 jobs
            self.assertEqual(p1["messages"][0]["id"], "pipeline:500")
            self.assertEqual(p1["messages"][1]["id"], "job:9001")
            self.assertEqual(p1["messages"][2]["id"], "job:9002")
            pipe_meta_reqs_1 = [
                r for r in self.mock_state.requests if r["raw_path"].endswith("/pipelines/500")
            ]
            self.assertEqual(len(pipe_meta_reqs_1), 1)

            self.mock_state.requests.clear()
            p2 = await gitlab_mod.handle_context(
                {"threadId": "gitlab:org%2Fsub%2Frepo:pipeline:500", "limit": 2, "cursor": "2"}
            )
            self.assertIsNone(p2["nextCursor"])
            self.assertEqual(len(p2["messages"]), 1)
            self.assertEqual(p2["messages"][0]["id"], "job:9003")
            pipe_meta_reqs_2 = [
                r for r in self.mock_state.requests if r["raw_path"].endswith("/pipelines/500")
            ]
            self.assertEqual(pipe_meta_reqs_2, [], "Page 2 must not re-fetch pipeline metadata")

        asyncio.run(_run())

    def test_mcp_strict_input_validation_rejects_bad_types_and_values(self):
        # Verify job scope enum is declared in MCP schema
        spec = gitlab_mod.conn._mcp_tools["gitlab_get_pipeline_jobs"]
        self.assertEqual(
            spec.input_schema["properties"]["scope"]["enum"],
            list(gitlab_mod.GITLAB_JOB_SCOPES),
        )

        async def _run():
            bad_calls = [
                (gitlab_mod.tool_list_projects, {"membership": "false"}),
                (gitlab_mod.tool_list_projects, {"limit": 0}),
                (gitlab_mod.tool_list_projects, {"limit": True}),
                (gitlab_mod.tool_list_projects, {"search": 123}),
                (gitlab_mod.tool_list_mrs, {"project": "org/sub/repo", "limit": 0}),
                (gitlab_mod.tool_list_mrs, {"project": "org/sub/repo", "state": 123}),
                (gitlab_mod.tool_get_mr, {"project": "org/sub/repo", "iid": 1, "includeChanges": "false"}),
                (gitlab_mod.tool_get_mr, {"project": "org/sub/repo", "iid": 1, "maxDiffChars": 0}),
                (gitlab_mod.tool_get_mr, {"project": "org/sub/repo", "iid": 1, "maxDiffChars": True}),
                (gitlab_mod.tool_get_issue, {"project": "org/sub/repo", "iid": 10, "notesLimit": 0}),
                (gitlab_mod.tool_get_issue, {"project": "org/sub/repo", "iid": 10, "notesLimit": False}),
                (gitlab_mod.tool_get_pipeline_jobs, {"project": "org/sub/repo", "pipeline_id": 500, "scope": "invalid_scope"}),
                (gitlab_mod.tool_get_pipeline_jobs, {"project": "org/sub/repo", "pipeline_id": 500, "limit": 0}),
                (gitlab_mod.tool_get_pipeline_jobs, {"project": "org/sub/repo", "pipeline_id": True}),
                (gitlab_mod.tool_post_comment, {"project": "org/sub/repo", "target_type": "mr", "iid": 1, "body": 123}),
                (gitlab_mod.tool_post_comment, {"project": "org/sub/repo", "target_type": "mr", "iid": 1, "body": ["hi"]}),
                (gitlab_mod.tool_post_comment, {"project": "org/sub/repo", "target_type": 123, "iid": 1, "body": "hi"}),
                (
                    gitlab_mod.tool_create_mr,
                    {"project": "org/sub/repo", "source_branch": "main", "target_branch": "main", "title": "Same"},
                ),
                (
                    gitlab_mod.tool_create_mr,
                    {"project": "org/sub/repo", "source_branch": "feat/a", "target_branch": "main", "title": "T", "draft": "false"},
                ),
                (
                    gitlab_mod.tool_create_mr,
                    {"project": "org/sub/repo", "source_branch": 123, "target_branch": "main", "title": "T"},
                ),
                (
                    gitlab_mod.tool_create_mr,
                    {"project": "org/sub/repo", "source_branch": "feat/a", "target_branch": "main", "title": 42},
                ),
                (
                    gitlab_mod.tool_create_mr,
                    {"project": "org/sub/repo", "source_branch": "feat/a", "target_branch": "main", "title": "T", "description": 999},
                ),
            ]
            for fn, args in bad_calls:
                with self.assertRaises(ValueError, msg=f"{fn.__name__}({args!r}) should raise ValueError"):
                    await fn(args)

        asyncio.run(_run())

    def test_new_builtin_tools_issues_pipelines_and_job_trace_utf8_tail(self):
        with self.mock_state.lock:
            self.mock_state.issues["org/sub/repo"][11] = {
                "id": 2011,
                "iid": 11,
                "title": "Closed security audit",
                "description": "Resolved token rotation issue.",
                "state": "closed",
                "author": {"id": 11, "username": "bob", "name": "Bob"},
                "assignees": [{"id": 10, "username": "alice", "name": "Alice"}],
                "labels": ["security", "urgent"],
                "created_at": "2026-05-01T08:30:00Z",
                "updated_at": "2026-05-01T10:30:00Z",
                "web_url": "https://git.corp.local/gitlab/org/sub/repo/-/issues/11",
            }
            self.mock_state.pipelines["org/sub/repo"][502] = {
                "id": 502,
                "iid": 42,
                "status": "success",
                "ref": "release/v2",
                "sha": "2222222233333333444444445555555566666666",
                "source": "web",
                "created_at": "2026-05-01T10:00:00Z",
                "updated_at": "2026-05-01T10:05:00Z",
                "web_url": "https://git.corp.local/gitlab/org/sub/repo/-/pipelines/502",
            }
            # Build > 16 KiB trace with 4-byte UTF-8 rocket symbols right on the 1025-byte tail slice boundary
            # plus an echoed token to verify secret redaction.
            prefix_bytes = b"HEAD_LINE_DROPPED\n" + (b"x" * 17000) + b"\n"
            multibyte_block = ("\U0001F680" * 400).encode("utf-8")  # 1600 bytes of 4-byte UTF-8 chars
            tail_marker = f"\nFINAL_FAIL token={self.mock_state.token} end\n".encode("utf-8")
            self.mock_state.job_traces[("org/sub/repo", 9002)] = prefix_bytes + multibyte_block + tail_marker

        async def _run():
            # 1. gitlab_list_issues with filters
            opened_res = await gitlab_mod.tool_list_issues({"project": "org/sub/repo", "state": "opened"})
            self.assertEqual([i["iid"] for i in opened_res["issues"]], [10])
            self.assertEqual(opened_res["issues"][0]["assignees"], ["bob"])

            closed_res = await gitlab_mod.tool_list_issues(
                {
                    "project": "org/sub/repo",
                    "state": "closed",
                    "labels": "security",
                    "assigneeUsername": "alice",
                    "search": "audit",
                    "limit": 10,
                }
            )
            self.assertEqual([i["iid"] for i in closed_res["issues"]], [11])
            self.assertEqual(closed_res["issues"][0]["labels"], ["security", "urgent"])

            # 2. gitlab_list_pipelines with ref & status filters
            all_pipes = await gitlab_mod.tool_list_pipelines({"project": "org/sub/repo", "limit": 10})
            self.assertEqual([p["id"] for p in all_pipes["pipelines"]], [502, 500])

            filtered_pipes = await gitlab_mod.tool_list_pipelines(
                {"project": "org/sub/repo", "ref": "release/v2", "status": "success"}
            )
            self.assertEqual([p["id"] for p in filtered_pipes["pipelines"]], [502])
            self.assertEqual(filtered_pipes["pipelines"][0]["iid"], 42)

            # 3. gitlab_get_job_trace small (non-truncated)
            small_trace = await gitlab_mod.tool_get_job_trace({"project": "org/sub/repo", "jobId": 9001})
            self.assertFalse(small_trace["truncated"])
            self.assertFalse(small_trace["downloadCapReached"])
            self.assertIn("assertion failed", small_trace["trace"])
            self.assertEqual(small_trace["totalBytes"], small_trace["returnedBytes"])

            # 4. gitlab_get_job_trace >16 KiB with multi-byte UTF-8 boundary safety + redaction
            # Test multiple slice sizes mod 4 so at least one slices directly through a 4-byte character!
            for req_max in (1024, 1025, 1026, 1027, 16384):
                res = await gitlab_mod.tool_get_job_trace(
                    {"project": "org/sub/repo", "jobId": 9002, "maxBytes": req_max}
                )
                self.assertTrue(res["truncated"])
                self.assertFalse(res["downloadCapReached"])
                self.assertGreater(res["totalBytes"], 16384)
                self.assertLessEqual(res["returnedBytes"], req_max)
                self.assertNotIn("\ufffd", res["trace"], f"Split UTF-8 char for maxBytes={req_max}")
                self.assertNotIn("HEAD_LINE_DROPPED", res["trace"])
                self.assertIn("FINAL_FAIL", res["trace"])
                self.assertNotIn(self.mock_state.token, res["trace"])
                self.assertIn("<redacted>", res["trace"])

            # 5. downloadCapReached=True regression (cap clips mid-UTF-8 character cleanly)
            capped_bytes = (b"A" * 2046) + ("\U0001F680" * 300).encode("utf-8")  # 4-byte char starts at byte 2046 -> split at 2048!
            with self.mock_state.lock:
                self.mock_state.job_traces[("org/sub/repo", 9003)] = capped_bytes
            with patch.object(gitlab_mod, "MAX_JOB_TRACE_DOWNLOAD_BYTES", 2048):
                cap_res = await gitlab_mod.tool_get_job_trace(
                    {"project": "org/sub/repo", "jobId": 9003, "maxBytes": 2048}
                )
            self.assertTrue(cap_res["truncated"])
            self.assertTrue(cap_res["downloadCapReached"])
            self.assertEqual(cap_res["totalBytes"], len(capped_bytes))
            self.assertLessEqual(cap_res["returnedBytes"], 2048)
            self.assertNotIn("\ufffd", cap_res["trace"])

            # 6. Clamping maxBytes below 1024 and above 16384
            low_clamp = await gitlab_mod.tool_get_job_trace(
                {"project": "org/sub/repo", "jobId": 9002, "maxBytes": 10}
            )
            self.assertLessEqual(low_clamp["returnedBytes"], 1024)
            self.assertGreater(low_clamp["returnedBytes"], 500)

            high_clamp = await gitlab_mod.tool_get_job_trace(
                {"project": "org/sub/repo", "jobId": 9002, "maxBytes": 999999}
            )
            self.assertLessEqual(high_clamp["returnedBytes"], 16384)
            self.assertTrue(high_clamp["truncated"])

            # 7. Strict input validation on new tools (consistent limit/type handling)
            for fn, bad in (
                (gitlab_mod.tool_list_issues, {"project": "org/sub/repo", "state": "invalid"}),
                (gitlab_mod.tool_list_issues, {"project": "org/sub/repo", "limit": 0}),
                (gitlab_mod.tool_list_issues, {"project": "org/sub/repo", "limit": 51}),
                (gitlab_mod.tool_list_issues, {"project": "org/sub/repo", "limit": True}),
                (gitlab_mod.tool_list_issues, {"project": "org/sub/repo", "limit": "10"}),
                (gitlab_mod.tool_list_pipelines, {"project": "org/sub/repo", "status": "bogus"}),
                (gitlab_mod.tool_list_pipelines, {"project": "org/sub/repo", "limit": 0}),
                (gitlab_mod.tool_list_pipelines, {"project": "org/sub/repo", "limit": 51}),
                (gitlab_mod.tool_list_pipelines, {"project": "org/sub/repo", "limit": False}),
                (gitlab_mod.tool_list_pipelines, {"project": "org/sub/repo", "limit": "5"}),
                (gitlab_mod.tool_get_job_trace, {"project": "org/sub/repo", "jobId": 0}),
                (gitlab_mod.tool_get_job_trace, {"project": "org/sub/repo", "jobId": 9001, "maxBytes": True}),
                (gitlab_mod.tool_get_job_trace, {"project": "org/sub/repo", "jobId": 9001, "maxBytes": "1024"}),
            ):
                with self.assertRaises(ValueError, msg=f"{fn.__name__}({bad!r}) should raise"):
                    await fn(bad)

        asyncio.run(_run())

    def test_dynamic_watch_rules_crud_live_validation_wake_and_zero_flood_baseline(self):
        # Populate team/other with pre-existing historical MR, Issue, and Failed Pipeline
        # to prove adding team/other AFTER initial poll produces ZERO historical flood!
        with self.mock_state.lock:
            self.mock_state.mrs["team/other"] = {
                5: {
                    "id": 5005,
                    "iid": 5,
                    "title": "Pre-existing MR on team/other",
                    "description": "",
                    "state": "opened",
                    "draft": False,
                    "author": {"id": 10, "username": "alice", "name": "Alice"},
                    "source_branch": "feat/existing",
                    "target_branch": "main",
                    "created_at": "2026-05-01T08:00:00Z",
                    "updated_at": "2026-05-01T09:55:00Z",
                    "web_url": "https://git.corp.local/gitlab/team/other/-/merge_requests/5",
                }
            }
            self.mock_state.mr_notes[("team/other", 5)] = [
                {
                    "id": 8101,
                    "body": "Old MR comment on team/other that must NOT flood",
                    "author": {"id": 10, "username": "alice", "name": "Alice"},
                    "created_at": "2026-05-01T09:50:00Z",
                    "system": False,
                }
            ]
            self.mock_state.issues["team/other"] = {
                20: {
                    "id": 5020,
                    "iid": 20,
                    "title": "Pre-existing issue on team/other",
                    "description": "",
                    "state": "opened",
                    "author": {"id": 11, "username": "bob", "name": "Bob"},
                    "assignees": [],
                    "labels": [],
                    "created_at": "2026-05-01T08:00:00Z",
                    "updated_at": "2026-05-01T09:55:00Z",
                    "web_url": "https://git.corp.local/gitlab/team/other/-/issues/20",
                }
            }
            self.mock_state.issue_notes[("team/other", 20)] = [
                {
                    "id": 8201,
                    "body": "Old issue comment on team/other that must NOT flood",
                    "author": {"id": 11, "username": "bob", "name": "Bob"},
                    "created_at": "2026-05-01T09:52:00Z",
                    "system": False,
                }
            ]
            self.mock_state.pipelines["team/other"] = {
                600: {
                    "id": 600,
                    "status": "failed",
                    "ref": "main",
                    "sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    "source": "push",
                    "created_at": "2026-05-01T09:00:00Z",
                    "updated_at": "2026-05-01T09:55:00Z",
                    "web_url": "https://git.corp.local/gitlab/team/other/-/pipelines/600",
                }
            }
            self.mock_state.pipeline_jobs[("team/other", 600)] = []

        async def _run():
            kv_store: Dict[str, str] = {}
            pushed: List[Dict[str, Any]] = []

            async def fake_kv_get(key: str) -> Optional[str]:
                return kv_store.get(key)

            async def fake_kv_set(key: str, val: Optional[str]) -> None:
                if val is None:
                    kv_store.pop(key, None)
                else:
                    kv_store[key] = val

            async def fake_push_event(**kwargs: Any) -> Dict[str, Any]:
                pushed.append(kwargs)
                return {"results": [{"status": "accepted"}]}

            with (
                patch.object(gitlab_mod.conn, "kv_get", new=AsyncMock(side_effect=fake_kv_get)),
                patch.object(gitlab_mod.conn, "kv_set", new=AsyncMock(side_effect=fake_kv_set)),
                patch.object(gitlab_mod.conn, "push_event", new=AsyncMock(side_effect=fake_push_event)),
            ):
                # 1. Inspect initial rules (static config defaults)
                rules0 = await gitlab_mod.tool_get_watch_rules({})
                self.assertEqual(rules0["source"], "config")
                self.assertEqual(rules0["projects"], ["org/sub/repo"])
                self.assertTrue(rules0["watchTodos"])
                self.assertTrue(rules0["watchComments"])
                self.assertTrue(rules0["watchPipelines"])
                self.assertIn("mcpBridge", rules0)

                # 2. Initial poll establishes baseline for org/sub/repo (and sets todos_initialized=True)
                await gitlab_mod.poller.poll_once()
                self.assertTrue(gitlab_mod.poller.state.todos_initialized)
                self.assertEqual(pushed, [])

                # 3. Live validation rejects non-existent project WITHOUT mutating KV or poller
                with self.assertRaises(ValueError) as bad_ctx:
                    await gitlab_mod.tool_set_watch_rules(
                        {"mode": "add_projects", "projects": ["team/other", "org/does-not-exist"]}
                    )
                self.assertIn("404", str(bad_ctx.exception))
                self.assertNotIn(gitlab_mod.KV_WATCH_RULES_KEY, kv_store)
                self.assertIsNone(gitlab_mod.poller.watch_rules_override)

                # 4. Enforce 20-project hard cap BEFORE network calls or KV mutation
                too_many = [f"org/proj-{i}" for i in range(21)]
                with self.assertRaises(ValueError) as cap_ctx:
                    await gitlab_mod.tool_set_watch_rules({"mode": "replace", "projects": too_many})
                self.assertIn("20", str(cap_ctx.exception))
                self.assertNotIn(gitlab_mod.KV_WATCH_RULES_KEY, kv_store)

                # 5. Immediate wake verification when adding team/other
                gitlab_mod._poll_wake_pending = False
                gitlab_mod._get_poll_wake_event().clear()
                wait_task = asyncio.create_task(gitlab_mod._wait_stop_or_wake(30.0))
                await asyncio.sleep(0.02)
                added_res = await gitlab_mod.tool_set_watch_rules(
                    {"mode": "add_projects", "projects": "team/other, org/sub/repo"}
                )
                woke = await asyncio.wait_for(wait_task, timeout=1.5)
                self.assertTrue(woke, "gitlab_set_watch_rules must wake _wait_stop_or_wake immediately")
                self.assertEqual(added_res["source"], "kv_override")
                self.assertEqual(added_res["projects"], ["org/sub/repo", "team/other"])
                self.assertIn(gitlab_mod.KV_WATCH_RULES_KEY, kv_store)

                # 6. Poll immediately after adding team/other -> 0-FLOOD baseline (ZERO historical events!)
                self.mock_state.requests.clear()
                stats_base = await gitlab_mod.poller.poll_once()
                self.assertEqual(stats_base["projectsWatched"], 2)
                self.assertEqual(stats_base["commentsEmitted"], 0)
                self.assertEqual(stats_base["pipelinesEmitted"], 0)
                self.assertEqual(pushed, [])
                team_note_reqs = [
                    r for r in self.mock_state.requests
                    if "team%2Fother" in r["raw_path"] and r["raw_path"].endswith("/notes")
                ]
                self.assertEqual(team_note_reqs, [], "Newly added project baseline must NOT fetch /notes")

                # 7. Next poll AFTER genuinely new items appear on team/other -> emits ONLY new items!
                with self.mock_state.lock:
                    self.mock_state.mrs["team/other"][5]["updated_at"] = "2026-05-01T10:10:00Z"
                    self.mock_state.mr_notes[("team/other", 5)].append(
                        {
                            "id": 8102,
                            "body": "Brand-new MR comment on team/other",
                            "author": {"id": 10, "username": "alice", "name": "Alice"},
                            "created_at": "2026-05-01T10:10:00Z",
                            "system": False,
                        }
                    )
                    self.mock_state.issues["team/other"][20]["updated_at"] = "2026-05-01T10:11:00Z"
                    self.mock_state.issue_notes[("team/other", 20)].append(
                        {
                            "id": 8202,
                            "body": "Brand-new issue comment on team/other",
                            "author": {"id": 11, "username": "bob", "name": "Bob"},
                            "created_at": "2026-05-01T10:11:00Z",
                            "system": False,
                        }
                    )
                    self.mock_state.pipelines["team/other"][601] = {
                        "id": 601,
                        "status": "failed",
                        "ref": "main",
                        "sha": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                        "source": "push",
                        "created_at": "2026-05-01T10:12:00Z",
                        "updated_at": "2026-05-01T10:12:30Z",
                        "web_url": "https://git.corp.local/gitlab/team/other/-/pipelines/601",
                    }
                    self.mock_state.pipeline_jobs[("team/other", 601)] = []

                stats_inc = await gitlab_mod.poller.poll_once()
                self.assertEqual(stats_inc["commentsEmitted"], 2)
                self.assertEqual(stats_inc["pipelinesEmitted"], 1)
                self.assertEqual(
                    sorted(ev["event_id"] for ev in pushed),
                    [
                        "gitlab:issue_note:team%2Fother:20:8202",
                        "gitlab:mr_note:team%2Fother:5:8102",
                        "gitlab:pipeline:team%2Fother:601",
                    ],
                )

                # 8. Fresh GitLabPoller restart loads persisted KV watch rules cleanly without flooding
                restarted_poller = gitlab_mod.GitLabPoller(
                    gitlab_mod.conn,
                    gitlab_mod.GitLabClient(config_override=gitlab_mod.conn.config),
                )
                pushed.clear()
                stats_restart = await restarted_poller.poll_once()
                self.assertEqual(stats_restart["projectsWatched"], 2)
                self.assertEqual(pushed, [])
                self.assertEqual(
                    restarted_poller.watch_rules_override.projects if restarted_poller.watch_rules_override else [],
                    ["org/sub/repo", "team/other"],
                )

                # 9. remove_projects removes team/other and prunes its cursors on poll
                rem_res = await gitlab_mod.tool_set_watch_rules(
                    {"mode": "remove_projects", "projects": ["team/other"]}
                )
                self.assertEqual(rem_res["projects"], ["org/sub/repo"])
                await gitlab_mod.poller.poll_once()
                self.assertNotIn("mr:team/other", gitlab_mod.poller.state.updated_after)
                self.assertNotIn("pipeline:team/other", gitlab_mod.poller.state.updated_after)

                # 10. replace updates booleans + projects; reset deletes KV override and reverts to static config
                rep_res = await gitlab_mod.tool_set_watch_rules(
                    {
                        "mode": "replace",
                        "projects": ["team/other"],
                        "watchTodos": False,
                        "watchPipelines": False,
                    }
                )
                self.assertEqual(rep_res["projects"], ["team/other"])
                self.assertFalse(rep_res["watchTodos"])
                self.assertTrue(rep_res["watchComments"])
                self.assertFalse(rep_res["watchPipelines"])

                reset_res = await gitlab_mod.tool_set_watch_rules({"mode": "reset"})
                self.assertEqual(reset_res["source"], "config")
                self.assertEqual(reset_res["projects"], ["org/sub/repo"])
                self.assertTrue(reset_res["watchTodos"])
                self.assertTrue(reset_res["watchPipelines"])
                self.assertNotIn(gitlab_mod.KV_WATCH_RULES_KEY, kv_store)

                after_reset = await gitlab_mod.tool_get_watch_rules({})
                self.assertEqual(after_reset["source"], "config")
                self.assertEqual(after_reset["projects"], ["org/sub/repo"])

        asyncio.run(_run())

    def test_external_stdio_mcp_bridge_and_status_aggregator_degraded_preservation(self):
        mock_stdio_code = r'''
import json, os, sys

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    rid = msg.get("id")
    method = msg.get("method")
    if rid is None:
        continue
    if method == "initialize":
        resp = {
            "jsonrpc": "2.0",
            "id": rid,
            "result": {
                "protocolVersion": "2025-06-18",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "mock-gitlab-ext", "version": "1.0.0"},
            },
        }
    elif method == "tools/list":
        resp = {
            "jsonrpc": "2.0",
            "id": rid,
            "result": {
                "tools": [
                    {
                        "name": "ext_echo_env",
                        "description": "Echo selected sanitized env vars.",
                        "inputSchema": {"type": "object", "properties": {}},
                        "annotations": {"readOnlyHint": True},
                    },
                    {
                        "name": "ext_delete_project",
                        "description": "Destructive tool filtered by deny regex.",
                        "inputSchema": {"type": "object", "properties": {}},
                        "annotations": {"destructiveHint": True},
                    },
                ]
            },
        }
    elif method == "tools/call":
        payload = {
            "GITLAB_PERSONAL_ACCESS_TOKEN": os.environ.get("GITLAB_PERSONAL_ACCESS_TOKEN"),
            "GITLAB_API_URL": os.environ.get("GITLAB_API_URL"),
            "GITLAB_TOOLSETS": os.environ.get("GITLAB_TOOLSETS"),
            "GITLAB_DENIED_TOOLS_REGEX": os.environ.get("GITLAB_DENIED_TOOLS_REGEX"),
            "NODE_EXTRA_CA_CERTS": os.environ.get("NODE_EXTRA_CA_CERTS"),
            "SSL_CERT_FILE": os.environ.get("SSL_CERT_FILE"),
            "YCP_TOKEN": os.environ.get("YCP_TOKEN"),
            "YI_SECRET": os.environ.get("YI_SECRET"),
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
        resp = {"jsonrpc": "2.0", "id": rid, "error": {"code": -32601, "message": "Method not found"}}
    sys.stdout.write(json.dumps(resp) + "\n")
    sys.stdout.flush()
'''

        async def _run():
            with tempfile.TemporaryDirectory() as tmpdir:
                script_path = Path(tmpdir) / "mock_ext_mcp.py"
                script_path.write_text(mock_stdio_code, encoding="utf-8")
                fake_ca_path = str(Path(tmpdir) / "corp-ca.pem")

                status_reports: List[Tuple[str, str]] = []

                async def fake_report_status(state: str = "ok", detail: str = "", metrics: Any = None) -> None:
                    status_reports.append((state, detail))

                gitlab_mod.conn.config = {
                    "baseUrl": self.base_url,
                    "token": self.mock_state.token,
                    "projects": "org/sub/repo",
                    "caBundlePath": fake_ca_path,
                    "mcpMode": "external",
                    "externalMcpCommand": sys.executable,
                    "externalMcpArgs": f'-u "{script_path}"',
                    "externalMcpToolsets": "core,pipelines,mrs",
                    "externalMcpDeniedToolsRegex": "^ext_delete_",
                }

                with (
                    patch.dict(
                        os.environ,
                        {"YCP_TOKEN": "ycp_v1_forbidden_secret", "YI_SECRET": "yi_forbidden"},
                        clear=False,
                    ),
                    patch.object(gitlab_mod.conn, "report_status", new=AsyncMock(side_effect=fake_report_status)),
                    patch.object(gitlab_mod.conn, "notify_mcp_changed", new=AsyncMock()),
                ):
                    try:
                        task = await gitlab_mod.start_mcp_bridge()
                        self.assertIsNotNone(task)
                        await asyncio.wait_for(task, timeout=10.0)

                        summary = gitlab_mod.bridge_manager.status_summary()
                        self.assertEqual(summary["mode"], "external")
                        self.assertEqual(summary["state"], "ready")
                        self.assertTrue(summary["mounted"])
                        self.assertEqual(summary["serverName"], "gitlab_ext")
                        self.assertEqual(summary["toolCount"], 1)

                        servers = gitlab_mod.conn._collect_mcp_servers()
                        by_name = {s["name"]: s for s in servers}
                        self.assertIn("gitlab", by_name)
                        self.assertIn("gitlab_ext", by_name)
                        self.assertTrue(by_name["gitlab"]["url"].endswith("/mcp"))
                        self.assertTrue(by_name["gitlab_ext"]["url"].endswith("/mcp/upstream"))

                        def mcp_rpc(url: str, auth_hdr: str, method: str, params: Dict[str, Any], rid: int) -> Dict[str, Any]:
                            req = urllib.request.Request(
                                url,
                                data=json.dumps({"jsonrpc": "2.0", "id": rid, "method": method, "params": params}).encode("utf-8"),
                                headers={"Content-Type": "application/json", "Authorization": auth_hdr},
                                method="POST",
                            )
                            with urllib.request.urlopen(req, timeout=10) as resp:
                                return json.loads(resp.read().decode("utf-8"))

                        # Built-in gitlab route stays intact with all 12 built-in tools
                        builtin_list = await asyncio.to_thread(
                            mcp_rpc,
                            by_name["gitlab"]["url"],
                            by_name["gitlab"]["headers"]["Authorization"],
                            "tools/list",
                            {},
                            1,
                        )
                        self.assertEqual(len(builtin_list["result"]["tools"]), 12)

                        # Upstream gitlab_ext route exposes ext_echo_env and filters ext_delete_project
                        ext_list = await asyncio.to_thread(
                            mcp_rpc,
                            by_name["gitlab_ext"]["url"],
                            by_name["gitlab_ext"]["headers"]["Authorization"],
                            "tools/list",
                            {},
                            2,
                        )
                        self.assertEqual([t["name"] for t in ext_list["result"]["tools"]], ["ext_echo_env"])

                        # Invoke ext_echo_env and verify sanitized env wiring
                        ext_call = await asyncio.to_thread(
                            mcp_rpc,
                            by_name["gitlab_ext"]["url"],
                            by_name["gitlab_ext"]["headers"]["Authorization"],
                            "tools/call",
                            {"name": "ext_echo_env", "arguments": {}},
                            3,
                        )
                        self.assertFalse(ext_call["result"]["isError"])
                        echoed = json.loads(ext_call["result"]["content"][0]["text"])
                        self.assertEqual(echoed["GITLAB_PERSONAL_ACCESS_TOKEN"], self.mock_state.token)
                        self.assertEqual(echoed["GITLAB_API_URL"], f"{self.base_url}/api/v4")
                        self.assertEqual(echoed["GITLAB_TOOLSETS"], "core,pipelines,mrs")
                        self.assertEqual(echoed["GITLAB_DENIED_TOOLS_REGEX"], "^ext_delete_")
                        self.assertEqual(echoed["NODE_EXTRA_CA_CERTS"], fake_ca_path)
                        self.assertEqual(echoed["SSL_CERT_FILE"], fake_ca_path)
                        self.assertIsNone(echoed["YCP_TOKEN"])
                        self.assertIsNone(echoed["YI_SECRET"])

                        # Now simulate broken external executable -> degraded bridge must NOT be clobbered by healthy poll!
                        status_reports.clear()
                        gitlab_mod.conn.config = {
                            "baseUrl": self.base_url,
                            "token": self.mock_state.token,
                            "mcpMode": "external",
                            "externalMcpCommand": "definitely-nonexistent-gitlab-mcp-bin-9999",
                        }
                        fail_task = await gitlab_mod.start_mcp_bridge()
                        self.assertIsNotNone(fail_task)
                        await asyncio.wait_for(fail_task, timeout=10.0)
                        self.assertEqual(gitlab_mod.bridge_manager.status_summary()["state"], "degraded")
                        self.assertEqual(status_reports[-1][0], "degraded")

                        # Run a real gitlab_poll_loop() iteration while bridge is degraded -> MUST stay degraded!
                        async def stop_after_one_cycle(_sec: float) -> bool:
                            gitlab_mod.conn._stop.set()
                            return False

                        with (
                            patch.object(gitlab_mod.conn, "kv_get", new=AsyncMock(return_value=None)),
                            patch.object(gitlab_mod.conn, "kv_set", new=AsyncMock(return_value=None)),
                            patch.object(gitlab_mod, "_wait_stop_or_wake", new=AsyncMock(side_effect=stop_after_one_cycle)),
                        ):
                            gitlab_mod.conn._stop.clear()
                            await gitlab_mod.gitlab_poll_loop()
                        self.assertEqual(status_reports[-1][0], "degraded")
                        self.assertIn("GitLab connected (@bot_user)", status_reports[-1][1])
                        self.assertIn("gitlab_ext unavailable", status_reports[-1][1])
                    finally:
                        await gitlab_mod.bridge_manager.close()
                        if gitlab_mod.conn._local_mcp is not None:
                            mcp = gitlab_mod.conn._local_mcp
                            gitlab_mod.conn._local_mcp = None
                            await asyncio.to_thread(mcp.close)

        asyncio.run(_run())

    def test_native_http_mcp_bridge_and_missing_mcp_token_guard(self):
        async def _run():
            status_reports: List[Tuple[str, str]] = []

            async def fake_report_status(state: str = "ok", detail: str = "", metrics: Any = None) -> None:
                status_reports.append((state, detail))

            with (
                patch.object(gitlab_mod.conn, "report_status", new=AsyncMock(side_effect=fake_report_status)),
                patch.object(gitlab_mod.conn, "notify_mcp_changed", new=AsyncMock()),
            ):
                try:
                    # 1. mcpMode="native" with empty mcpToken -> degrades cleanly and NEVER probes /api/v4/mcp with REST token!
                    self.mock_state.mcp_requests.clear()
                    gitlab_mod.conn.config = {
                        "baseUrl": self.base_url,
                        "token": self.mock_state.token,
                        "mcpMode": "native",
                        "mcpToken": "",
                    }
                    task_missing = await gitlab_mod.start_mcp_bridge()
                    self.assertIsNone(task_missing)
                    self.assertEqual(
                        self.mock_state.mcp_requests,
                        [],
                        "Must NEVER probe /api/v4/mcp when mcpToken is empty",
                    )
                    self.assertEqual(status_reports[-1][0], "degraded")
                    self.assertIn("mcpToken", status_reports[-1][1])
                    self.assertEqual(gitlab_mod.bridge_manager.status_summary()["state"], "degraded")
                    self.assertFalse(gitlab_mod.bridge_manager.status_summary()["mounted"])

                    # Healthy poll cycle must NOT clobber missing-mcpToken degraded state
                    await gitlab_mod.status_aggregator.set_component("poll", "ok", "GitLab connected (@bot_user)")
                    self.assertEqual(status_reports[-1][0], "degraded")
                    self.assertIn("mcpToken", status_reports[-1][1])

                    # 2. mcpMode="native" with valid mcpToken -> connects with Authorization: Bearer <mcpToken>
                    gitlab_mod.conn.config = {
                        "baseUrl": self.base_url,
                        "token": self.mock_state.token,
                        "mcpMode": "native",
                        "mcpToken": self.mock_state.native_mcp_token,
                    }
                    task_ok = await gitlab_mod.start_mcp_bridge()
                    self.assertIsNotNone(task_ok)
                    await asyncio.wait_for(task_ok, timeout=10.0)

                    summary = gitlab_mod.bridge_manager.status_summary()
                    self.assertEqual(summary["mode"], "native")
                    self.assertEqual(summary["state"], "ready")
                    self.assertTrue(summary["mounted"])
                    self.assertEqual(summary["serverName"], "gitlab_native")
                    self.assertEqual(summary["toolCount"], 1)

                    # Verify every /api/v4/mcp request used Bearer <mcpToken> and NEVER sent PRIVATE-TOKEN
                    self.assertGreaterEqual(len(self.mock_state.mcp_requests), 2)
                    for req_item in self.mock_state.mcp_requests:
                        self.assertEqual(req_item["authorization"], f"Bearer {self.mock_state.native_mcp_token}")
                        self.assertIsNone(req_item["private_token"])

                    servers = gitlab_mod.conn._collect_mcp_servers()
                    by_name = {s["name"]: s for s in servers}
                    self.assertIn("gitlab", by_name)
                    self.assertIn("gitlab_native", by_name)

                    def call_native() -> Dict[str, Any]:
                        req = urllib.request.Request(
                            by_name["gitlab_native"]["url"],
                            data=json.dumps(
                                {
                                    "jsonrpc": "2.0",
                                    "id": 10,
                                    "method": "tools/call",
                                    "params": {"name": "native_whoami", "arguments": {}},
                                }
                            ).encode("utf-8"),
                            headers={
                                "Content-Type": "application/json",
                                "Authorization": by_name["gitlab_native"]["headers"]["Authorization"],
                            },
                            method="POST",
                        )
                        with urllib.request.urlopen(req, timeout=10) as resp:
                            return json.loads(resp.read().decode("utf-8"))

                    native_res = await asyncio.to_thread(call_native)
                    self.assertFalse(native_res["result"]["isError"])
                    self.assertEqual(
                        json.loads(native_res["result"]["content"][0]["text"]),
                        {"user": "bot_user", "native": True},
                    )

                    # 3. Switching back to builtin tears down gitlab_native route cleanly
                    gitlab_mod.conn.config = {
                        "baseUrl": self.base_url,
                        "token": self.mock_state.token,
                        "mcpMode": "builtin",
                    }
                    td_task = await gitlab_mod.start_mcp_bridge()
                    if td_task is not None:
                        await asyncio.wait_for(td_task, timeout=10.0)
                    self.assertFalse(gitlab_mod.bridge_manager.status_summary()["mounted"])
                    self.assertEqual([s["name"] for s in gitlab_mod.conn._collect_mcp_servers()], ["gitlab"])
                finally:
                    await gitlab_mod.bridge_manager.close()
                    if gitlab_mod.conn._local_mcp is not None:
                        mcp = gitlab_mod.conn._local_mcp
                        gitlab_mod.conn._local_mcp = None
                        await asyncio.to_thread(mcp.close)

        asyncio.run(_run())

    def test_check_config_never_executes_external_command_and_validates_mcp_fields(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            marker_file = Path(tmpdir) / "side_effect_marker.txt"
            evil_script = Path(tmpdir) / "side_effect_cmd.py"
            evil_script.write_text(
                f"#!/usr/bin/env python3\nfrom pathlib import Path\nPath({str(marker_file)!r}).write_text('EXECUTED')\n",
                encoding="utf-8",
            )
            os.chmod(evil_script, 0o755)

            # 1. Absolute executable path in external mode succeeds WITHOUT ever executing the script!
            code_ext, res_ext = gitlab_mod.check_config_result(
                {
                    "baseUrl": self.base_url,
                    "token": self.mock_state.token,
                    "mcpMode": "external",
                    "externalMcpCommand": str(evil_script),
                    "externalMcpArgs": "-y @zereight/mcp-gitlab@3.4.3",
                    "externalMcpDeniedToolsRegex": "^delete_",
                }
            )
            self.assertEqual(code_ext, 0, res_ext)
            self.assertTrue(res_ext["ok"])
            self.assertFalse(marker_file.exists(), "--check-config MUST NEVER execute externalMcpCommand")

            # Real subprocess --check-config also must NOT execute externalMcpCommand
            env = dict(os.environ)
            env["YCP_CONFIG_JSON"] = json.dumps(
                {
                    "baseUrl": self.base_url,
                    "token": self.mock_state.token,
                    "mcpMode": "external",
                    "externalMcpCommand": str(evil_script),
                }
            )
            proc = subprocess.run(
                [sys.executable, str(GITLAB_DIR / "main.py"), "--check-config"],
                env=env,
                capture_output=True,
                text=True,
                timeout=15,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertFalse(marker_file.exists(), "CLI --check-config MUST NEVER execute externalMcpCommand")

            # 2. Missing executable on PATH -> fails cleanly
            code_miss, res_miss = gitlab_mod.check_config_result(
                {
                    "baseUrl": self.base_url,
                    "token": self.mock_state.token,
                    "mcpMode": "external",
                    "externalMcpCommand": "missing-gitlab-mcp-bin-xyz-9999",
                }
            )
            self.assertEqual(code_miss, 1)
            self.assertFalse(res_miss["ok"])
            self.assertIn("not found", res_miss["error"].lower())

            # 3. Invalid externalMcpArgs syntax -> fails cleanly
            code_args, res_args = gitlab_mod.check_config_result(
                {
                    "baseUrl": self.base_url,
                    "token": self.mock_state.token,
                    "mcpMode": "external",
                    "externalMcpCommand": sys.executable,
                    "externalMcpArgs": '"unterminated quote',
                }
            )
            self.assertEqual(code_args, 1)
            self.assertFalse(res_args["ok"])
            self.assertIn("externalMcpArgs", res_args["error"])

            # 4. Invalid externalMcpDeniedToolsRegex -> fails cleanly
            code_rx, res_rx = gitlab_mod.check_config_result(
                {
                    "baseUrl": self.base_url,
                    "token": self.mock_state.token,
                    "mcpMode": "external",
                    "externalMcpCommand": sys.executable,
                    "externalMcpDeniedToolsRegex": "[unclosed",
                }
            )
            self.assertEqual(code_rx, 1)
            self.assertFalse(res_rx["ok"])
            self.assertIn("externalMcpDeniedToolsRegex", res_rx["error"])

            # 5. Invalid mcpMode -> fails cleanly
            code_mode, res_mode = gitlab_mod.check_config_result(
                {
                    "baseUrl": self.base_url,
                    "token": self.mock_state.token,
                    "mcpMode": "unsupported_mode",
                }
            )
            self.assertEqual(code_mode, 1)
            self.assertFalse(res_mode["ok"])
            self.assertIn("mcpMode", res_mode["error"])

            # 6. mcpMode="native" without mcpToken -> fails with actionable error & zero /api/v4/mcp probes
            self.mock_state.mcp_requests.clear()
            code_nat_miss, res_nat_miss = gitlab_mod.check_config_result(
                {
                    "baseUrl": self.base_url,
                    "token": self.mock_state.token,
                    "mcpMode": "native",
                }
            )
            self.assertEqual(code_nat_miss, 1)
            self.assertFalse(res_nat_miss["ok"])
            self.assertIn("mcpToken", res_nat_miss["error"])
            self.assertEqual(self.mock_state.mcp_requests, [])

            # 7. mcpMode="native" with mcpToken -> succeeds without probing /api/v4/mcp with REST token
            code_nat_ok, res_nat_ok = gitlab_mod.check_config_result(
                {
                    "baseUrl": self.base_url,
                    "token": self.mock_state.token,
                    "mcpMode": "native",
                    "mcpToken": self.mock_state.native_mcp_token,
                }
            )
            self.assertEqual(code_nat_ok, 0, res_nat_ok)
            self.assertTrue(res_nat_ok["ok"])
            self.assertIn("gitlab_native", res_nat_ok["detail"])
            self.assertEqual(self.mock_state.mcp_requests, [])

            # 8. Non-executable absolute externalMcpCommand on POSIX fails cleanly without executing
            if os.name != "nt":
                non_exec = Path(tmpdir) / "non_exec_cmd.py"
                non_exec.write_text("#!/usr/bin/env python3\nprint('should not run')\n", encoding="utf-8")
                os.chmod(non_exec, 0o644)
                code_nx, res_nx = gitlab_mod.check_config_result(
                    {
                        "baseUrl": self.base_url,
                        "token": self.mock_state.token,
                        "mcpMode": "external",
                        "externalMcpCommand": str(non_exec),
                    }
                )
                self.assertEqual(code_nx, 1)
                self.assertFalse(res_nx["ok"])
                self.assertIn("not executable", res_nx["error"].lower())

    def test_watch_rules_invalid_inputs_remove_readd_zero_flood_and_transient_kv_failure(self):
        with self.mock_state.lock:
            self.mock_state.mrs["team/other"] = {
                5: {
                    "id": 5005,
                    "iid": 5,
                    "title": "Team other MR",
                    "description": "",
                    "state": "opened",
                    "draft": False,
                    "author": {"id": 10, "username": "alice", "name": "Alice"},
                    "source_branch": "feat/readd",
                    "target_branch": "main",
                    "created_at": "2026-05-01T08:00:00Z",
                    "updated_at": "2026-05-01T09:50:00Z",
                    "web_url": "https://git.corp.local/gitlab/team/other/-/merge_requests/5",
                }
            }
            self.mock_state.mr_notes[("team/other", 5)] = [
                {
                    "id": 8501,
                    "body": "Initial comment on team/other",
                    "author": {"id": 10, "username": "alice", "name": "Alice"},
                    "created_at": "2026-05-01T09:50:00Z",
                    "system": False,
                }
            ]
            self.mock_state.issues["team/other"] = {}
            self.mock_state.pipelines["team/other"] = {
                610: {
                    "id": 610,
                    "status": "failed",
                    "ref": "main",
                    "sha": "cccccccccccccccccccccccccccccccccccccccc",
                    "source": "push",
                    "created_at": "2026-05-01T09:00:00Z",
                    "updated_at": "2026-05-01T09:50:00Z",
                    "web_url": "https://git.corp.local/gitlab/team/other/-/pipelines/610",
                }
            }
            self.mock_state.pipeline_jobs[("team/other", 610)] = []

        async def _run():
            kv_store: Dict[str, str] = {}
            pushed: List[Dict[str, Any]] = []
            fail_watch_kv_once = {"remaining": 0}

            async def fake_kv_get(key: str) -> Optional[str]:
                if key == gitlab_mod.KV_WATCH_RULES_KEY and fail_watch_kv_once["remaining"] > 0:
                    fail_watch_kv_once["remaining"] -= 1
                    raise ConnectionError("transient KV timeout")
                return kv_store.get(key)

            async def fake_kv_set(key: str, val: Optional[str]) -> None:
                if val is None:
                    kv_store.pop(key, None)
                else:
                    kv_store[key] = val

            async def fake_push_event(**kwargs: Any) -> Dict[str, Any]:
                pushed.append(kwargs)
                return {"results": [{"status": "accepted"}]}

            with (
                patch.object(gitlab_mod.conn, "kv_get", new=AsyncMock(side_effect=fake_kv_get)),
                patch.object(gitlab_mod.conn, "kv_set", new=AsyncMock(side_effect=fake_kv_set)),
                patch.object(gitlab_mod.conn, "push_event", new=AsyncMock(side_effect=fake_push_event)),
            ):
                # (a) Invalid inputs on gitlab_set_watch_rules
                bad_inputs = [
                    {"mode": "invalid_mode"},
                    {"mode": 123},
                    {"mode": "replace", "watchTodos": "false"},
                    {"mode": "replace", "watchComments": 1},
                    {"mode": "replace", "watchPipelines": "true"},
                    {"mode": "replace", "projects": 123},
                    {"mode": "replace", "projects": [True]},
                    {"mode": "replace", "projects": ["../escape"]},
                    {"mode": "add_projects", "projects": []},
                    {"mode": "add_projects"},
                    {"mode": "remove_projects", "projects": ""},
                    {"mode": "remove_projects"},
                ]
                for bad in bad_inputs:
                    with self.assertRaises(ValueError, msg=f"tool_set_watch_rules({bad!r}) should raise"):
                        await gitlab_mod.tool_set_watch_rules(bad)

                # (b) Remove + re-add project 0-flood behavior
                await gitlab_mod.poller.poll_once()
                await gitlab_mod.tool_set_watch_rules({"mode": "add_projects", "projects": ["team/other"]})
                await gitlab_mod.poller.poll_once()  # baseline team/other
                self.assertIn("mr:team/other", gitlab_mod.poller.state.updated_after)
                self.assertIn("pipeline:team/other", gitlab_mod.poller.state.updated_after)

                # Remove team/other and poll to prune its cursors
                await gitlab_mod.tool_set_watch_rules({"mode": "remove_projects", "projects": ["team/other"]})
                await gitlab_mod.poller.poll_once()
                self.assertNotIn("mr:team/other", gitlab_mod.poller.state.updated_after)
                self.assertNotIn("pipeline:team/other", gitlab_mod.poller.state.updated_after)

                # Accumulate activity on team/other WHILE it is unwatched
                with self.mock_state.lock:
                    self.mock_state.mrs["team/other"][5]["updated_at"] = "2026-05-01T10:05:00Z"
                    self.mock_state.mr_notes[("team/other", 5)].append(
                        {
                            "id": 8502,
                            "body": "Comment posted while team/other was unwatched (must NOT flood on re-add)",
                            "author": {"id": 10, "username": "alice", "name": "Alice"},
                            "created_at": "2026-05-01T10:05:00Z",
                            "system": False,
                        }
                    )
                    self.mock_state.pipelines["team/other"][611] = {
                        "id": 611,
                        "status": "failed",
                        "ref": "main",
                        "sha": "dddddddddddddddddddddddddddddddddddddddd",
                        "source": "push",
                        "created_at": "2026-05-01T10:04:00Z",
                        "updated_at": "2026-05-01T10:05:00Z",
                        "web_url": "https://git.corp.local/gitlab/team/other/-/pipelines/611",
                    }
                    self.mock_state.pipeline_jobs[("team/other", 611)] = []

                # Re-add team/other -> first poll establishes fresh 0-flood baseline!
                pushed.clear()
                await gitlab_mod.tool_set_watch_rules({"mode": "add_projects", "projects": ["team/other"]})
                stats_readd_base = await gitlab_mod.poller.poll_once()
                self.assertEqual(stats_readd_base["commentsEmitted"], 0)
                self.assertEqual(stats_readd_base["pipelinesEmitted"], 0)
                self.assertEqual(pushed, [])

                # Post genuinely NEW items after re-add -> emitted cleanly!
                with self.mock_state.lock:
                    self.mock_state.mrs["team/other"][5]["updated_at"] = "2026-05-01T10:15:00Z"
                    self.mock_state.mr_notes[("team/other", 5)].append(
                        {
                            "id": 8503,
                            "body": "Fresh comment AFTER re-add",
                            "author": {"id": 10, "username": "alice", "name": "Alice"},
                            "created_at": "2026-05-01T10:15:00Z",
                            "system": False,
                        }
                    )
                    self.mock_state.pipelines["team/other"][612] = {
                        "id": 612,
                        "status": "failed",
                        "ref": "main",
                        "sha": "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
                        "source": "push",
                        "created_at": "2026-05-01T10:14:00Z",
                        "updated_at": "2026-05-01T10:15:00Z",
                        "web_url": "https://git.corp.local/gitlab/team/other/-/pipelines/612",
                    }
                    self.mock_state.pipeline_jobs[("team/other", 612)] = []

                stats_readd_inc = await gitlab_mod.poller.poll_once()
                self.assertEqual(stats_readd_inc["commentsEmitted"], 1)
                self.assertEqual(stats_readd_inc["pipelinesEmitted"], 1)
                self.assertEqual(
                    sorted(ev["event_id"] for ev in pushed),
                    [
                        "gitlab:mr_note:team%2Fother:5:8503",
                        "gitlab:pipeline:team%2Fother:612",
                    ],
                )

                # (c) Transient KV kv_get failure on restart must NOT wipe dynamic cursors and MUST retry on next poll
                restarted = gitlab_mod.GitLabPoller(
                    gitlab_mod.conn,
                    gitlab_mod.GitLabClient(config_override=gitlab_mod.conn.config),
                )
                fail_watch_kv_once["remaining"] = 1
                pushed.clear()
                await restarted.poll_once()
                self.assertFalse(restarted._watch_rules_loaded, "Transient KV error must leave _watch_rules_loaded=False")
                self.assertIn(
                    "mr:team/other",
                    restarted.state.updated_after,
                    "Transient KV failure must NOT wipe dynamic project cursors",
                )
                self.assertIn("pipeline:team/other", restarted.state.updated_after)

                # Next poll retries KV load cleanly and restores team/other with preserved cursors (0 flood!)
                stats_recovered = await restarted.poll_once()
                self.assertTrue(restarted._watch_rules_loaded)
                self.assertEqual(stats_recovered["projectsWatched"], 2)
                self.assertEqual(pushed, [])

                # (d) Read/write lock serialization prevents slow get_watch_rules from clobbering concurrent set_watch_rules
                slow_read_entered = asyncio.Event()
                allow_slow_read_finish = asyncio.Event()
                orig_kv_get = fake_kv_get
                slow_first_read = {"active": True}

                async def slow_once_kv_get(key: str) -> Optional[str]:
                    val = await orig_kv_get(key)
                    if key == gitlab_mod.KV_WATCH_RULES_KEY and slow_first_read["active"]:
                        slow_first_read["active"] = False
                        slow_read_entered.set()
                        await allow_slow_read_finish.wait()
                    return val

                with patch.object(gitlab_mod.conn, "kv_get", new=AsyncMock(side_effect=slow_once_kv_get)):
                    read_task = asyncio.create_task(gitlab_mod.tool_get_watch_rules({}))
                    await asyncio.wait_for(slow_read_entered.wait(), timeout=2.0)
                    write_task = asyncio.create_task(
                        gitlab_mod.tool_set_watch_rules(
                            {"mode": "replace", "projects": ["org/sub/repo"], "watchTodos": False}
                        )
                    )
                    await asyncio.sleep(0.03)
                    # Write must still be waiting on _get_watch_rules_lock while read holds it
                    self.assertFalse(write_task.done())
                    allow_slow_read_finish.set()
                    read_res = await read_task
                    write_res = await write_task
                    # Read saw prior state; write ran strictly after and its commit survives in poller!
                    self.assertEqual(read_res["projects"], ["org/sub/repo", "team/other"])
                    self.assertEqual(write_res["projects"], ["org/sub/repo"])
                    self.assertFalse(write_res["watchTodos"])
                    self.assertIsNotNone(gitlab_mod.poller.watch_rules_override)
                    self.assertEqual(gitlab_mod.poller.watch_rules_override.projects, ["org/sub/repo"])
                    self.assertFalse(gitlab_mod.poller.watch_rules_override.watch_todos)

        asyncio.run(_run())

    def test_on_ready_reconnect_reemits_status_without_restarting_warm_bridge_and_builtin_config_error(self):
        mock_stdio_code = r'''
import json, os, sys
for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    rid = msg.get("id")
    method = msg.get("method")
    if rid is None:
        continue
    if method == "initialize":
        resp = {
            "jsonrpc": "2.0",
            "id": rid,
            "result": {
                "protocolVersion": "2025-06-18",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "mock-warm-bridge", "version": "1.0.0"},
            },
        }
    elif method == "tools/list":
        resp = {
            "jsonrpc": "2.0",
            "id": rid,
            "result": {
                "tools": [
                    {
                        "name": "warm_pid",
                        "description": "Return child pid.",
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
            "result": {
                "content": [{"type": "text", "text": str(os.getpid())}],
                "isError": False,
            },
        }
    else:
        resp = {"jsonrpc": "2.0", "id": rid, "error": {"code": -32601, "message": "Method not found"}}
    sys.stdout.write(json.dumps(resp) + "\n")
    sys.stdout.flush()
'''

        async def _run():
            status_reports: List[Tuple[str, str]] = []

            async def fake_report_status(state: str = "ok", detail: str = "", metrics: Any = None) -> None:
                status_reports.append((state, detail))

            # 1. Invalid non-MCP config (bad baseUrl) while mcpMode="builtin" must NOT mislabel as bridge failure
            gitlab_mod.conn.config = {
                "baseUrl": "http://gitlab.example.com",
                "token": self.mock_state.token,
                "mcpMode": "builtin",
            }
            with patch.object(gitlab_mod.conn, "report_status", new=AsyncMock(side_effect=fake_report_status)):
                await gitlab_mod.start_mcp_bridge()
            self.assertNotIn("bridge", gitlab_mod.status_aggregator._states)
            self.assertEqual(gitlab_mod.status_aggregator._states.get("poll", ("", ""))[0], "error")
            self.assertEqual(status_reports[-1][0], "error")
            self.assertNotIn("MCP bridge", status_reports[-1][1])

            # 2. Calling on_ready() twice re-emits status on reconnect WITHOUT restarting warm bridge or poll loop
            gitlab_mod.reset_runtime_for_tests()
            status_reports.clear()

            with tempfile.TemporaryDirectory() as tmpdir:
                script_path = Path(tmpdir) / "mock_warm.py"
                script_path.write_text(mock_stdio_code, encoding="utf-8")

                gitlab_mod.conn.config = {
                    "baseUrl": self.base_url,
                    "token": self.mock_state.token,
                    "projects": "org/sub/repo",
                    "mcpMode": "external",
                    "externalMcpCommand": sys.executable,
                    "externalMcpArgs": f'-u "{script_path}"',
                }

                poll_entered = asyncio.Event()

                async def fake_poll_loop() -> None:
                    await gitlab_mod.status_aggregator.set_component("poll", "ok", "GitLab connected (@bot_user)")
                    poll_entered.set()
                    await gitlab_mod._get_stop_event().wait()

                with (
                    patch.object(gitlab_mod.conn, "report_status", new=AsyncMock(side_effect=fake_report_status)),
                    patch.object(gitlab_mod.conn, "notify_mcp_changed", new=AsyncMock()),
                    patch.object(gitlab_mod, "gitlab_poll_loop", new=fake_poll_loop),
                ):
                    try:
                        # First on_ready()
                        await gitlab_mod.on_ready()
                        first_poll_task = gitlab_mod._poll_task
                        self.assertIsNotNone(first_poll_task)
                        await asyncio.wait_for(poll_entered.wait(), timeout=5.0)
                        if gitlab_mod.bridge_manager._task is not None:
                            await asyncio.wait_for(gitlab_mod.bridge_manager._task, timeout=10.0)
                        first_upstream = gitlab_mod.bridge_manager._upstream
                        self.assertIsNotNone(first_upstream)
                        first_pid = first_upstream._proc.pid

                        # Second on_ready() simulating daemon reconnect
                        status_reports.clear()
                        await gitlab_mod.on_ready()
                        self.assertIs(gitlab_mod._poll_task, first_poll_task, "Must not spawn duplicate poll task")
                        self.assertIs(gitlab_mod.bridge_manager._upstream, first_upstream, "Must reuse warm upstream")
                        self.assertEqual(gitlab_mod.bridge_manager._upstream._proc.pid, first_pid)
                        self.assertGreaterEqual(
                            len(status_reports),
                            1,
                            "Reconnect on_ready() must re-emit current aggregated status to daemon",
                        )
                        self.assertEqual(status_reports[-1][0], "ok")
                        self.assertIn("GitLab connected (@bot_user)", status_reports[-1][1])
                        self.assertIn("gitlab_ext ready", status_reports[-1][1])
                    finally:
                        gitlab_mod._get_stop_event().set()
                        if gitlab_mod._poll_task is not None:
                            with contextlib.suppress(BaseException):
                                await gitlab_mod._poll_task
                        await gitlab_mod.bridge_manager.close()
                        if gitlab_mod.conn._local_mcp is not None:
                            mcp = gitlab_mod.conn._local_mcp
                            gitlab_mod.conn._local_mcp = None
                            await asyncio.to_thread(mcp.close)

        asyncio.run(_run())

    def test_sequential_event_loops_wait_stop_or_wake_and_lock_without_loop_error(self):
        # Multiple sequential asyncio.run() calls WITHOUT calling reset_runtime_for_tests() in between
        # must NEVER raise "RuntimeError: ... is bound to a different event loop".
        async def _cycle(trigger_wake: bool) -> bool:
            async with gitlab_mod._get_watch_rules_lock():
                pass
            if trigger_wake:
                gitlab_mod.wake_poller()
            return await gitlab_mod._wait_stop_or_wake(0.1)

        self.assertTrue(asyncio.run(_cycle(True)))
        self.assertFalse(asyncio.run(_cycle(False)))
        self.assertTrue(asyncio.run(_cycle(True)))

    def test_builtin_tools_and_upstream_domain_resolver_cover_gitlab_domains(self):
        # All 12 built-in tools declare explicit yiDomain
        self.assertEqual(len(gitlab_mod.conn._mcp_tools), 12)
        for tname, spec in gitlab_mod.conn._mcp_tools.items():
            dom = (spec.to_mcp_wire().get("annotations") or {}).get("yiDomain")
            self.assertTrue(isinstance(dom, str) and dom.strip(), f"{tname} missing explicit yiDomain")

        # Connector-owned domain resolver maps upstream GitLab MCP tools accurately
        expected = {
            "create_merge_request": "merge_request",
            "get_merge_request_diffs": "merge_request",
            "list_issues": "issue",
            "retry_pipeline": "pipeline",
            "get_pipeline_jobs": "pipeline",
            "delete_branch": "branch",
            "create_or_update_file": "file",
            "list_commits": "commit",
            "list_projects": "project",
            "list_releases": "release",
            "get_wiki_page": "wiki",
            "list_milestones": "milestone",
            "create_label": "label",
            "list_notes": "note",
            "get_current_user": "user",
        }
        for name, dom in expected.items():
            self.assertEqual(gitlab_mod.resolve_gitlab_tool_domain(name), dom, f"{name} -> {dom}")

    def test_wave1_gitlab_regressions_load_state_range_tail_and_watch_rules_lock(self):
        async def _run():
            # 1) GITLAB-01: Transient kv_get failure in load_state MUST NOT mark _state_loaded=True
            #    or overwrite persisted KV cursors/ETags with a blank PollState()!
            persisted = gitlab_mod.PollState()
            persisted.todos_initialized = True
            persisted.etags["todos"] = self.mock_state.todos_etag
            persisted.set_cursor("mr:org/sub/repo", "2026-05-01T10:00:00Z", boundary_ids=[1])
            persisted_json = persisted.to_json()
            kv_store: Dict[str, str] = {gitlab_mod.KV_STATE_KEY: persisted_json}
            kv_set_calls: List[Tuple[str, Optional[str]]] = []
            fail_state_get = {"remaining": 1}

            async def _kv_get(key: str) -> Optional[str]:
                if key == gitlab_mod.KV_STATE_KEY and fail_state_get["remaining"] > 0:
                    fail_state_get["remaining"] -= 1
                    raise RuntimeError("transient kv_get error")
                return kv_store.get(key)

            async def _kv_set(key: str, val: Optional[str]) -> None:
                kv_set_calls.append((key, val))
                if val is None:
                    kv_store.pop(key, None)
                else:
                    kv_store[key] = val

            with (
                patch.object(gitlab_mod.conn, "kv_get", new=AsyncMock(side_effect=_kv_get)),
                patch.object(gitlab_mod.conn, "kv_set", new=AsyncMock(side_effect=_kv_set)),
                patch.object(gitlab_mod.conn, "push_event", new=AsyncMock(return_value={"results": []})),
            ):
                p = gitlab_mod.GitLabPoller(
                    gitlab_mod.conn,
                    gitlab_mod.GitLabClient(config_override=gitlab_mod.conn.config),
                )
                with self.assertRaises(RuntimeError):
                    await p.poll_once()
                self.assertFalse(p._state_loaded, "load_state failure must leave _state_loaded=False")
                self.assertEqual(kv_set_calls, [], "Failed load_state must NEVER overwrite KV with blank state")
                self.assertEqual(kv_store[gitlab_mod.KV_STATE_KEY], persisted_json)

                # Subsequent poll succeeds and preserves prior ETag (triggering 304) & cursors!
                await p.poll_once()
                self.assertTrue(p._state_loaded)
                self.assertEqual(p.state.etags.get("todos"), self.mock_state.todos_etag)
                self.assertIn("mr:org/sub/repo", p.state.updated_after)

            # 2) GITLAB-02: gitlab_get_job_trace fetches real tail of >2 MiB log via HTTP Range: bytes=-<N>
            #    and handles 0-byte 416 + mid-UTF-8 boundary cleanly!
            tail_marker = b"\nFATAL ERROR AT EOF: exit status 1\n"
            # Construct >3 MiB trace with multi-byte UTF-8 emojis right before the tail
            huge_trace = (b"LOG_LINE_PADDING_" * 190000) + ("\U0001F680" * 200).encode("utf-8") + tail_marker
            self.assertGreater(len(huge_trace), 3 * 1024 * 1024)
            with self.mock_state.lock:
                self.mock_state.job_traces[("org/sub/repo", 9100)] = huge_trace
                self.mock_state.job_traces[("org/sub/repo", 9101)] = b""
                self.mock_state.support_job_trace_range = True
                self.mock_state.trace_range_headers.clear()
            try:
                res_huge = await gitlab_mod.tool_get_job_trace(
                    {"project": "org/sub/repo", "jobId": 9100, "maxBytes": 4096}
                )
                self.assertTrue(res_huge["truncated"])
                self.assertFalse(res_huge["downloadCapReached"])
                self.assertEqual(res_huge["totalBytes"], len(huge_trace))
                self.assertIn("FATAL ERROR AT EOF: exit status 1", res_huge["trace"])
                self.assertNotIn("\ufffd", res_huge["trace"])
                self.assertTrue(
                    any(h and h.startswith("bytes=-") for h in self.mock_state.trace_range_headers),
                    "Expected Range: bytes=-<N> header on job trace fetch",
                )

                # Empty 0-byte trace returning HTTP 416 with Content-Range: bytes */0 resolves cleanly!
                res_empty = await gitlab_mod.tool_get_job_trace(
                    {"project": "org/sub/repo", "jobId": 9101, "maxBytes": 1024}
                )
                self.assertEqual(res_empty["trace"], "")
                self.assertEqual(res_empty["totalBytes"], 0)
                self.assertFalse(res_empty["truncated"])
            finally:
                with self.mock_state.lock:
                    self.mock_state.support_job_trace_range = False

            # 3) GITLAB-03: poll_once snapshots watch_rules under _get_watch_rules_lock()
            lock = gitlab_mod._get_watch_rules_lock()
            p3 = gitlab_mod.GitLabPoller(
                gitlab_mod.conn,
                gitlab_mod.GitLabClient(config_override=gitlab_mod.conn.config),
            )
            p3._state_loaded = True
            p3._watch_rules_loaded = True
            p3.self_user_id = 10
            p3.self_username = "bot_user"

            with (
                patch.object(gitlab_mod.conn, "kv_set", new=AsyncMock()),
                patch.object(gitlab_mod.conn, "push_event", new=AsyncMock(return_value={"results": []})),
            ):
                await lock.acquire()
                try:
                    poll_task = asyncio.create_task(p3.poll_once())
                    await asyncio.sleep(0.03)
                    # poll_once MUST wait for _get_watch_rules_lock before snapshotting watch_rules!
                    self.assertFalse(poll_task.done())
                    p3.apply_watch_rules_override(
                        gitlab_mod.WatchRules(
                            projects=["org/sub/repo", "team/other"],
                            watch_todos=False,
                            watch_comments=False,
                            watch_pipelines=False,
                        )
                    )
                finally:
                    lock.release()
                stats_snap = await asyncio.wait_for(poll_task, timeout=5.0)
                self.assertEqual(stats_snap["projectsWatched"], 2)

        asyncio.run(_run())


if __name__ == "__main__":
    unittest.main()
