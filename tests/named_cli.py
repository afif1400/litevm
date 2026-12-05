"""The CLI the named workspace tests drive. LITEVM_TEST_CLI=scripts/litevm selects the Python one."""
import os
from pathlib import Path
import shutil

ROOT = Path(__file__).resolve().parents[1]
CLI = ROOT / os.environ.get("LITEVM_TEST_CLI", "target/release/litevm")


def pilot_cli(checkout):
    """Install the CLI into a private checkout whose target/release holds test helpers."""
    tools = checkout / "target/release"
    tools.mkdir(parents=True)
    if CLI.parent.name == "scripts":
        shutil.copytree(ROOT / "scripts", checkout / "scripts", ignore=shutil.ignore_patterns("__pycache__"))
        return checkout / "scripts" / CLI.name
    os.link(CLI, tools / "litevm")
    return tools / "litevm"
