"""Tests that play sound aloud, and those that need a graphics card, say so with a mark and are skipped where there is none
(GitHub's machines have neither). Everything else runs everywhere."""

from __future__ import annotations

import functools

import pytest

import reelport as rp
from reelport import stage


@functools.cache
def no_sound() -> str:
    """Why nothing can be heard here, or ""."""
    try:
        return "" if any(d["default"] for d in rp.devices()) else "no sound output"
    except rp.ReelportError as e:
        return str(e)


@functools.cache
def no_card() -> str:
    """Why nothing is drawn on a graphics card here, or ""."""
    try:
        with stage.Stage(64, 64):
            return ""
    except rp.ReelportError as e:
        return str(e)


def pytest_configure(config):
    config.addinivalue_line("markers", "sound_output: plays on a sound output, and is skipped where there is none")
    config.addinivalue_line("markers", "graphics_card: needs a graphics card, and is skipped where there is none")


def pytest_runtest_setup(item):
    for mark, why in (("sound_output", no_sound), ("graphics_card", no_card)):
        if item.get_closest_marker(mark) and why():
            pytest.skip(why())
