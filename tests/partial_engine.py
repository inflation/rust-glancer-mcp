#!/usr/bin/env python3
"""LSP fixture. Reject every unexpected request so dispatch filtering is observable."""

from pathlib import Path
import json
import os
import sys
import time


def send(msg):
    data = json.dumps(dict(jsonrpc="2.0", **msg)).encode()
    sys.stdout.buffer.write(f"Content-Length: {len(data)}\r\n\r\n".encode() + data)
    sys.stdout.buffer.flush()


def status(ready):
    send(
        {
            "method": "experimental/serverStatus",
            "params": {"health": "ok", "quiescent": ready},
        }
    )


attempts = {}
closed = []
opened = []
active = {}
source = sys.stdin.buffer
while line := source.readline():
    headers = {}
    while line.strip():
        key, value = line.decode("ascii").split(":", 1)
        headers[key.lower()] = value.strip()
        line = source.readline()
    msg = json.loads(source.read(int(headers["content-length"])))
    if msg.get("method") == "initialized" and Path(".close_lsp_output").exists():
        os.close(sys.stdout.fileno())
        time.sleep(60)
    if msg.get("method") == "initialized":
        send(
            {
                "id": "config",
                "method": "workspace/configuration",
                "params": {"items": [{}, {}]},
            }
        )
        send({"id": "unknown", "method": "test/unknown", "params": {}})
    if "method" not in msg:
        if msg["id"] == "config":
            assert msg["result"] == [None, None]
            if marker := os.getenv("TEST_CONFIG_ACK"):
                Path(marker).touch()
        elif msg["id"] == "unknown":
            assert msg["error"]["code"] == -32601
        continue
    if msg.get("method") == "initialized" and Path(".pause_lsp_input").exists():
        time.sleep(60)
    if msg.get("method") == "textDocument/didOpen":
        doc = msg["params"]["textDocument"]
        opened.append(doc["uri"])
        active[doc["uri"]] = doc["text"]
    if msg.get("method") == "textDocument/didChange":
        uri = msg["params"]["textDocument"]["uri"]
        old = active[uri].replace("\r\n", "\n").replace("\r", "\n").split("\n")
        (edit,) = msg["params"]["contentChanges"]
        assert edit["range"] == {
            "start": {"line": 0, "character": 0},
            "end": {
                "line": len(old) - 1,
                "character": len(old[-1].encode("utf-16-le")) // 2,
            },
        }
        active[uri] = edit["text"]
    if msg.get("method") == "textDocument/didClose":
        closed.append(msg["params"]["textDocument"]["uri"])
        active.pop(closed[-1])
    if "id" not in msg:
        continue
    if msg["method"] == "initialize":
        assert msg["params"]["capabilities"]["experimental"]["serverStatusNotification"]
        result = {
            "capabilities": {
                "textDocumentSync": {
                    "openClose": True,
                    "change": 2,
                    "save": {"includeText": True},
                },
                "testPid": os.getpid(),
                "testTarget": os.getenv("CARGO_TARGET_DIR"),
                "testRoot": msg["params"]["rootUri"],
                "completionProvider": {"resolveProvider": False},
                "typeDefinitionProvider": True,
                "renameProvider": True,
                "hoverProvider": False,
                "workspaceSymbolProvider": True,
                "futureExampleProvider": {"experimental": True},
            }
        }
        if Path(".invalid_capabilities").exists():
            result = {"capabilities": None}
    elif msg["method"] == "textDocument/typeDefinition":
        if "typeDefinition" not in attempts:
            attempts["typeDefinition"] = 1
            status(False)
            result = None
        else:
            status(True)
            start = {"line": 0, "character": 0}
            result = {
                "uri": msg["params"]["textDocument"]["uri"],
                "range": {"start": start, "end": start},
            }
    elif msg["method"] == "textDocument/completion":
        if Path(".invalid_response").exists():
            send({"id": msg["id"]})
            continue
        result = []
    else:
        assert msg["method"] == "workspace/symbol", msg
        query = msg["params"]["query"]
        attempts[query] = attempts.get(query, 0) + 1
        n = attempts[query]
        result = []
        if query == "delayed-route":
            if n <= 12:
                send(
                    {
                        "id": msg["id"],
                        "error": {
                            "code": -32801,
                            "message": "the document analysis route is still being resolved",
                        },
                    }
                )
                continue
            result = [{"name": query}]
        elif query == "wrong-id":
            send({"id": str(msg["id"]), "result": []})
            continue
        elif query == "still-indexing":
            status(False)
        elif query == "active":
            result = [{"name": uri} for uri in active]
        elif query == "opened":
            result = [{"name": uri} for uri in opened]
        elif query == "closed":
            result = [{"name": uri} for uri in closed]
        elif query == "stall":
            status(False)
            time.sleep(60)
        elif query == "cold":
            # A server that hasn't emitted a status yet can return a temporary miss.
            if n == 2:
                result = [{"name": "cold"}]
        elif query == "indexing":
            if n == 1:
                status(False)
            elif n == 2:
                # The reply was computed before indexing finished.
                status(True)
            elif n == 3:
                result = [{"name": "indexing"}]
        elif query == "reindex":
            if n == 1:
                status(False)
                status(True)
            elif n == 2:
                result = [{"name": "reindex"}]
        elif query == "warm":
            assert n == 1, "a healthy, quiescent miss should be returned immediately"
        else:
            raise AssertionError(query)
    send({"id": msg["id"], "result": result})
