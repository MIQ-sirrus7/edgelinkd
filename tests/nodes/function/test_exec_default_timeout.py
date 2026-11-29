import os

import pytest

from tests import TEST_EDGELINLKD_CONFIG, run_single_node_with_msgs_ntimes


@pytest.mark.asyncio
@pytest.mark.parametrize('spawn', [False, True])
@pytest.mark.parametrize(('timer', 'default_ms', 'expected'), [
    (None, 0, {"code": 0}),
    (None, 100, {"code": None, "signal": "SIGTERM"}),
    ("0", 100, {"code": None, "signal": "SIGTERM"}),
    ("2", 100, {"code": 0}),
    ("0.1", 2000, {"code": None, "signal": "SIGTERM"}),
])
async def test_runtime_default_exec_timer(spawn, timer, default_ms, expected, tmp_path, monkeypatch):
    monkeypatch.chdir(tmp_path)
    (tmp_path / 'pause.py').write_text('import time\ntime.sleep(0.45)\n')
    python = 'python' if os.name == 'nt' else 'python3'
    node = {"type": "exec", "useSpawn": spawn, "command": f"{python} pause.py", "addpay": False,
            "wires": [[], [], ["2"]]}
    if timer is not None:
        node["timer"] = timer
    config = {"runtime": {**TEST_EDGELINLKD_CONFIG["runtime"], "flow": {"exec_default_timeout_ms": default_ms}}}
    messages = await run_single_node_with_msgs_ntimes(node, [{}], 1, config=config)
    assert messages[0]["payload"] == expected
