"""Subtitles through the C interface: the readers (rp_subs_read), from bytes and from a file, and subtitles shown
over the video (rp_subs_load, rp_select_track)."""
from __future__ import annotations

from pathlib import Path

import pytest

import reelport as rp

ASS = """[Script Info]
ScriptType: v4.00+
PlayResX: 1280
PlayResY: 720

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Top,Arial,48,&H0000FFFF,&H00FF8000,&H00000000,&H80000000,-1,0,0,0,100,100,0,0,1,3,1,8,40,40,30,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 2,0:00:01.00,0:00:02.50,Top,Ann,0,0,12,,{\\b1}Bold{\\b0}, then\\Nsecond line
"""


def test_subrip_from_bytes():
    s = rp.read_subtitles(b"1\r\n00:00:00,500 --> 00:00:02,000\r\nHello, <i>world</i>\r\n\r\n")
    assert (s.format, s.code_page, s.fps, s.script) == ("Srt", 65001, None, None)
    assert s.cues == [rp.Cue(500.0, 2000.0, "Hello, world", "Hello, <i>world</i>", "")]


def test_ass_keeps_its_script(tmp_path: Path):
    f = tmp_path / "a.ass"
    f.write_text(ASS, encoding="utf-8")
    s = rp.read_subtitles(f)
    assert s.format == "Ass" and s.cues[0][:3] == (1000.0, 2500.0, "Bold, then\nsecond line")
    assert s.script is not None
    assert dict(s.script["info"])["PlayResY"] == "720"
    st = s.script["styles"][0]
    assert (st["name"], st["primary"], st["back"], st["bold"], st["alignment"]) == ("Top", 0xFFFF, 0x80000000, -1, 8)
    assert s.script["events"] == [[2, "Top", "Ann", 0, 0, 12, ""]]


def test_legacy_code_pages_guessed_or_given_and_frame_rates():
    ru = "1\n00:00:01,000 --> 00:00:02,000\nПривет, мир!\n".encode("cp1251")
    assert (rp.read_subtitles(ru).code_page, rp.read_subtitles(ru).cues[0].text) == (1251, "Привет, мир!")
    assert rp.read_subtitles(ru, code_page=1252).cues[0].text != "Привет, мир!"
    d = rp.read_subtitles(b"{25}{50}Hi\n")
    assert (d.format, d.fps, d.fps_assumed) == ("MicroDvd", 23.976, True)
    d = rp.read_subtitles(b"{25}{50}Hi\n", fps=25.0)
    assert (d.fps, d.fps_assumed, d.cues[0].start_ms) == (25.0, False, 1000.0)


def test_what_is_not_subtitles_fails_with_a_reason():
    with pytest.raises(rp.ReelportError) as e:
        rp.read_subtitles(b"just some words\n")
    assert e.value.code == rp.Code.IO and "not a subtitle format" in e.value.message
    with pytest.raises(rp.ReelportError):
        rp.read_subtitles(b"")


FX = Path(__file__).resolve().parents[2] / "reelport" / "fixtures"


def test_subtitle_tracks_are_listed_with_their_flags():
    subs = [t for t in rp.probe(FX / "subs.mkv")["tracks"] if t["kind"] == "subtitle"]
    assert [(t["codec"], t["language"], t["default"], t["forced"], t["playable"]) for t in subs] == [
        ("subrip", "eng", True, False, True), ("ass", "jpn", False, True, True)]
    mp4 = [t for t in rp.probe(FX / "subs.mp4")["tracks"] if t["kind"] == "subtitle"]
    assert [(t["codec"], t["language"], t["default"]) for t in mp4] == [("mov_text", "deu", True)]


def test_embedded_text_tracks_read_back():
    subs = [t["id"] for t in rp.probe(FX / "subs.mkv")["tracks"] if t["kind"] == "subtitle"]
    s = rp.read_subtitle_track(FX / "subs.mkv", subs[0])
    assert s.format == "Srt"
    assert [c[:3] for c in s.cues] == [(100.0, 400.0, "Hello there"), (500.0, 900.0, "Two\nlines")]
    a = rp.read_subtitle_track(FX / "subs.mkv", subs[1])
    assert a.format == "Ass" and [c[:3] for c in a.cues] == [(200.0, 700.0, "Bold, then\nsecond")]
    assert a.script is not None and a.script["styles"][0]["alignment"] == 8
    assert a.script["events"] == [[1, "Top", "Ann", 0, 0, 0, ""]]
    t = rp.read_subtitle_track(FX / "subs.mp4", rp.probe(FX / "subs.mp4")["tracks"][1]["id"])
    # FFmpeg wrote the <i> as a tx3g style box: the sample's text is plain
    assert t.format == "MovText" and [c[:3] for c in t.cues] == [(100.0, 400.0, "Hello there"), (500.0, 900.0, "Two\nlines")]
    with pytest.raises(rp.ReelportError):
        rp.read_subtitle_track(FX / "subs.mkv", 99)


# ---- shown while playing (interface version 7) -----------------------------------------------------------------------
SMALL_ASS = """[Script Info]
ScriptType: v4.00+
PlayResX: 64
PlayResY: 48

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,20,&H00FFFFFF,&H00FFFFFF,&H00000000,&H00000000,-1,0,0,0,100,100,0,0,1,1,0,2,2,2,4,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:00.50,0:00:01.00,Default,,0,0,0,,Hi
"""


def frame_at(p: rp.Player, t: float):
    """The frame for `t` (a seek's preview keyframe skipped) as BGRA ints."""
    import time

    np = pytest.importorskip("numpy")
    p.seek(t)
    end = time.monotonic() + 10
    while time.monotonic() < end:
        f = p.take_frame()
        if f is not None and abs(f[0].pts - t) < 0.004 and not f[0].preview:
            return np.frombuffer(f[1], np.uint8).astype(int)
        time.sleep(0.003)
    raise AssertionError(f"no frame for {t}")


def drawn_at(p: rp.Player, t: float, clean, least: int):
    """The frame for `t` once more than `least` of its pixels differ from `clean`: on a busy PC the picture can come first
    and its subtitle after it. The last frame seen when that doesn't happen within 5 s."""
    import time

    np = pytest.importorskip("numpy")
    got, end = frame_at(p, t), time.monotonic() + 5
    while changed(got, clean) <= least and time.monotonic() < end:
        f = p.take_frame()
        if f is not None and abs(f[0].pts - t) < 0.004 and not f[0].preview:
            got = np.frombuffer(f[1], np.uint8).astype(int)
        time.sleep(0.003)
    return got


def changed(a, b) -> int:
    """Pixels where a channel differs by more than 12 (the corpus scoring's rule)."""
    return int((abs(a - b).reshape(-1, 4)[:, :3].max(axis=1) > 12).sum())


def test_subtitles_show_on_the_frames_their_times_say(tmp_path: Path):
    # t64.mkv: 30 fps; the cue is 0.5 to 1.0 s, frames 15 to 29
    edges = [14 / 30, 15 / 30, 29 / 30, 30 / 30]
    ass = tmp_path / "hi.ass"
    ass.write_text(SMALL_ASS, encoding="utf-8")
    srt = tmp_path / "hi.srt"
    srt.write_text("1\n00:00:00,500 --> 00:00:01,000\nHello there\n", encoding="utf-8")
    with rp.Player(FX / "t64.mkv", hidden=True, muted=True, paused=True, host_frames=True) as p:
        clean = {t: frame_at(p, t) for t in edges}
        p.load_subtitles(ass)
        on = {t: changed(drawn_at(p, t, clean[t], 30) if t in edges[1:3] else frame_at(p, t), clean[t]) for t in edges}
        # the cue's first and last frames carry it; the frames just outside are the video's own, untouched
        assert on[15 / 30] > 30 and on[29 / 30] > 30 and on[14 / 30] == 0 and on[30 / 30] == 0, on
        assert not any(t.selected for t in p.tracks() if t.kind == rp.TrackKind.SUBTITLE)
        # plain SubRip in the modern look: smaller at 48 lines, still drawn
        p.load_subtitles(srt)
        assert changed(drawn_at(p, 15 / 30, clean[15 / 30], 10), clean[15 / 30]) > 10
        p.load_subtitles(None)
        assert changed(frame_at(p, 15 / 30), clean[15 / 30]) == 0
        with pytest.raises(rp.ReelportError):
            p.load_subtitles(tmp_path / "missing.srt")
        bad = tmp_path / "bad.srt"
        bad.write_bytes(b"\x00\x01\x02 not subtitles")
        with pytest.raises(rp.ReelportError):
            p.load_subtitles(bad)


def test_a_text_track_of_the_file_is_shown_once_picked():
    import time
    with rp.Player(FX / "subs.mkv", hidden=True, muted=True, paused=True, host_frames=True) as p:
        # 10 fps; the SubRip track's cues: 0.1 to 0.4 s and 0.5 to 0.9 s
        clean = {t: frame_at(p, t) for t in (0.2, 0.4)}
        track = next(t for t in p.tracks() if t.kind == rp.TrackKind.SUBTITLE and t.codec == "subrip")
        p.select_track(rp.TrackKind.SUBTITLE, track.id)
        end = time.monotonic() + 10
        while time.monotonic() < end and not any(t.selected and t.id == track.id for t in p.tracks()):
            time.sleep(0.01)
        assert any(t.selected and t.id == track.id for t in p.tracks()), "the track was never shown"
        assert changed(frame_at(p, 0.2), clean[0.2]) > 10
        assert changed(frame_at(p, 0.4), clean[0.4]) == 0
        p.select_track(rp.TrackKind.SUBTITLE, 0)
        assert changed(frame_at(p, 0.2), clean[0.2]) == 0
        assert not any(t.selected for t in p.tracks() if t.kind == rp.TrackKind.SUBTITLE)


# ---- picture subtitles (Blu-ray, DVD, DVB, XSUB) ---------------------------------------------------------------------
def ink_box(a, b) -> tuple[int, int, int, int, int]:
    """The box (x0, y0, x1, y1) of the pixels changed between two 64 x 48 frames, and how many."""
    np = pytest.importorskip("numpy")
    mask = (abs(a - b).reshape(48, 64, 4)[..., :3].max(axis=2) > 12)
    ys, xs = np.nonzero(mask)
    if len(xs) == 0:
        return (0, 0, 0, 0, 0)
    return (int(xs.min()), int(ys.min()), int(xs.max()) + 1, int(ys.max()) + 1, int(mask.sum()))


def test_a_blu_ray_sup_file_shows_its_box_on_its_frames(tmp_path: Path):
    from pgs_box import sup
    box = tmp_path / "box.sup"
    box.write_bytes(sup())
    # t64.mkv: 30 fps; the box shows from 0.5 to 1.0 s, frames 15 to 29, at (8, 30), 16 x 8, red
    edges = [14 / 30, 15 / 30, 29 / 30, 30 / 30]
    with rp.Player(FX / "t64.mkv", hidden=True, muted=True, paused=True, host_frames=True) as p:
        clean = {t: frame_at(p, t) for t in edges}
        p.load_subtitles(box)
        for t in edges:
            f = frame_at(p, t)
            got = ink_box(f, clean[t])
            if t in (15 / 30, 29 / 30):
                # exactly the box: the picture's size is the video's, so it is laid on pixel for pixel
                assert got == (8, 30, 24, 38, 128), (t, got)
                b, g, r, _ = f.reshape(48, 64, 4)[33, 15]
                assert r >= 250 and g <= 4 and b <= 4, (t, (r, g, b))
            else:
                assert got[4] == 0, (t, got)
        p.load_subtitles(None)
        assert ink_box(frame_at(p, 15 / 30), clean[15 / 30])[4] == 0


def test_a_picture_track_of_the_file_is_shown_once_picked():
    import time
    track = next(t for t in rp.probe(FX / "t64-pgs.mkv")["tracks"] if t["kind"] == "subtitle")
    assert (track["codec"], track["language"], track["playable"]) == ("hdmv_pgs_subtitle", "eng", True)
    with rp.Player(FX / "t64-pgs.mkv", hidden=True, muted=True, paused=True, host_frames=True) as p:
        clean = {t: frame_at(p, t) for t in (0.6, 1.0)}
        p.select_track(rp.TrackKind.SUBTITLE, track["id"])
        end = time.monotonic() + 10
        while time.monotonic() < end and not any(t.selected and t.id == track["id"] for t in p.tracks()):
            time.sleep(0.01)
        assert any(t.selected and t.id == track["id"] for t in p.tracks()), "the track was never shown"
        assert ink_box(frame_at(p, 0.6), clean[0.6]) == (8, 30, 24, 38, 128)
        assert ink_box(frame_at(p, 1.0), clean[1.0])[4] == 0
        p.select_track(rp.TrackKind.SUBTITLE, 0)
        assert ink_box(frame_at(p, 0.6), clean[0.6])[4] == 0


def test_a_delay_moves_every_subtitle_by_its_time(tmp_path: Path):
    from pgs_box import sup
    srt = tmp_path / "hi.srt"
    srt.write_text("1\n00:00:00,500 --> 00:00:01,000\nHello there\n", encoding="utf-8")
    box = tmp_path / "box.sup"
    box.write_bytes(sup())
    # t64.mkv: 30 fps, so 100 ms is 3 frames; both files show from frame 15 to frame 29
    frames = [12 / 30, 14 / 30, 15 / 30, 17 / 30, 18 / 30, 29 / 30, 30 / 30, 32 / 30, 33 / 30]
    with rp.Player(FX / "t64.mkv", hidden=True, muted=True, paused=True, host_frames=True) as p:
        clean = {t: frame_at(p, t) for t in frames}

        def shown() -> list[int]:
            return [round(t * 30) for t in frames if changed(frame_at(p, t), clean[t]) > 0]
        for sub in (srt, box):
            p.load_subtitles(sub)
            p.set_subtitle_delay(100)  # later: frames 18 to 32
            assert shown() == [18, 29, 30, 32], sub.name
            p.set_subtitle_delay(-100)  # sooner: frames 12 to 26
            assert shown() == [12, 14, 15, 17, 18], sub.name
            p.set_subtitle_delay(0)
            assert shown() == [15, 17, 18, 29], sub.name
        with pytest.raises(rp.ReelportError):
            p.set_subtitle_delay(float("nan"))


def test_subtitles_are_kept_above_the_hosts_controls(tmp_path: Path):
    from pgs_box import sup
    box = tmp_path / "box.sup"
    box.write_bytes(sup())
    with rp.Player(FX / "t64.mkv", hidden=True, muted=True, paused=True, host_frames=True) as p:
        clean = frame_at(p, 0.6)
        p.load_subtitles(box)
        # the box is 16 x 8 at (8, 30) in a 64 x 48 picture
        for lift, want in ((0, (8, 30, 24, 38, 128)), (8, (8, 30, 24, 38, 128)), (16, (8, 24, 24, 32, 128)),
                           (20, (8, 20, 24, 28, 128)), (48, (8, 0, 24, 8, 128)), (0, (8, 30, 24, 38, 128))):
            p.set_subtitle_lift(lift)
            got = ink_box(frame_at(p, 0.6), clean)
            # the box exactly; its pixels all but where the video under it is already as red
            assert got[:4] == want[:4] and got[4] >= 120, (lift, got)
