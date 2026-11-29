import os

import pytest

from tests import TEST_EDGELINLKD_CONFIG, edgelink


@pytest.mark.asyncio
async def test_concurrent_command_limit_keeps_kill_available(tmp_path, monkeypatch):
    monkeypatch.chdir(tmp_path)
    (tmp_path / 'pause.py').write_text('import sys, time\ntime.sleep(float(sys.argv[1]))\n')
    python = 'python' if os.name == 'nt' else 'python3'
    flow = [
        {"id": "0", "type": "tab"},
        {"id": "1", "z": "0", "type": "exec", "useSpawn": True, "command": f"{python} pause.py",
         "addpay": "payload", "wires": [[], [], ["2"]]},
        {"id": "2", "z": "0", "type": "test-once"},
        {"id": "3", "z": "0", "type": "catch", "scope": ["1"], "wires": [["2"]]},
    ]
    # The first command can only complete within the observation window if the kill is delivered.
    inputs = [("1", {"topic": "first", "payload": 2}, 0),
              ("1", {"topic": "busy", "payload": 0}, 10),
              ("1", {"kill": "SIGTERM"}, 250),
              ("1", {"topic": "next", "payload": 0}, 650)]
    config = {"runtime": {**TEST_EDGELINLKD_CONFIG["runtime"], "flow": {"exec_max_concurrency": 1}}}
    messages = await edgelink.run_flows_for_once(1.4, flow, inputs, config)
    by_topic = {msg["topic"]: msg for msg in messages}
    assert len(messages) == 3
    assert "concurrent command limit" in by_topic["busy"]["error"]["message"]
    assert by_topic["first"]["payload"] == {"code": None, "signal": "SIGTERM"}
    assert by_topic["next"]["payload"] == {"code": 0}
