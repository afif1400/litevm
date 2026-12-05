"""The CLI the named workspace tests drive."""
import os
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
CLI = ROOT / "target/release/litevm"


def pilot_cli(checkout):
    """Install the CLI into a private checkout whose target/release holds test helpers."""
    tools = checkout / "target/release"
    tools.mkdir(parents=True)
    os.link(CLI, tools / "litevm")
    return tools / "litevm"
