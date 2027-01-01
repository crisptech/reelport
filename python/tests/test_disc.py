"""Discs (interface version 12): an image file, a host's block source and a folder read file for file.

fixtures/disc-udf250.iso is a UDF 2.50 image (metadata partition) made by the Rust tests' image builder; its files
hold a pattern this test computes itself, so it knows every checksum without reading the image another way."""
from __future__ import annotations

import hashlib
from pathlib import Path

import pytest

import reelport as rp

ROOT = Path(__file__).resolve().parents[2]
FIXTURE = ROOT / "reelport" / "fixtures" / "disc-udf250.iso"
M64 = (1 << 64) - 1


def pat(seed: int, n: int) -> bytes:
    """The builder's pattern: octet o is byte o % 8 of ((o >> 3) + (seed << 40)) * 0x9E3779B97F4A7C15."""
    out = bytearray(n)
    for w in range((n + 7) // 8):
        x = (((w + (seed << 40)) & M64) * 0x9E3779B97F4A7C15) & M64
        chunk = x.to_bytes(8, "little")
        out[w * 8:w * 8 + 8] = chunk[:max(0, min(8, n - w * 8))]
    return bytes(out)


WANT = {
    "BDMV/STREAM/00000.m2ts": hashlib.sha256(pat(22, 96 * 1024 + 5)).hexdigest(),
    "BDMV/index.bdmv": hashlib.sha256(pat(21, 1234)).hexdigest(),
    "readme ♪.txt": hashlib.sha256(pat(23, 10)).hexdigest(),
}


def hashes(d: rp.Disc) -> dict[str, str]:
    return {f["path"]: hashlib.sha256(d.read(f["path"])).hexdigest() for f in d.files}


@pytest.fixture(autouse=True)
def no_disc_left_open():
    yield
    assert rp.discs_open() == 0


def test_an_image_file_reads_file_for_file():
    with rp.Disc(FIXTURE) as d:
        info = d.info()
        assert info["source"] == "image" and info["file_system"] == "UDF 2.50" and info["layout"] == "bluray"
        assert info["notes"] == [] and info["sectors"] == FIXTURE.stat().st_size // rp.SECTOR
        assert hashes(d) == WANT
        assert d.read("bdmv\\INDEX.BDMV", 1000, 500) == pat(21, 1234)[1000:]  # any case, either separator; to the end
        with pytest.raises(rp.ReelportError) as e:
            d.read("BDMV/none.bdmv", 0, 10)
        assert e.value.code == rp.Code.NOT_FOUND
        with pytest.raises(rp.ReelportError) as e:
            d.read("BDMV", 0, 10)
        assert e.value.code == rp.Code.UNSUPPORTED
        assert d.sectors(0, 2) == FIXTURE.read_bytes()[:2 * rp.SECTOR]
        with pytest.raises(rp.ReelportError) as e:
            d.sectors(info["sectors"], 1)
        assert "sector" in e.value.message and e.value.code == rp.Code.IO


def test_a_host_block_source_gives_the_same_files_and_is_closed_once():
    data = FIXTURE.read_bytes()
    calls = {"reads": 0, "most": 0, "closed": 0}

    def read(sector: int, count: int) -> bytes:
        calls["reads"] += 1
        calls["most"] = max(calls["most"], count)
        return data[sector * rp.SECTOR:(sector + count) * rp.SECTOR]

    def close() -> None:
        calls["closed"] += 1

    d = rp.Disc.from_source(read, len(data) // rp.SECTOR, close, name="test source")
    assert d.info()["source"] == "host" and d.info()["name"] == "test source"
    assert hashes(d) == WANT
    assert calls["reads"] > 0 and calls["most"] <= 256 and calls["closed"] == 0
    d.close()
    assert calls["closed"] == 1


def test_a_host_source_that_gives_wrong_data_is_caught_by_the_checksum():
    # the control: one octet changed in the middle of the stream file's sectors
    data = bytearray(FIXTURE.read_bytes())
    with rp.Disc(FIXTURE) as d:
        entry = next(f for f in d.files if f["path"] == "BDMV/STREAM/00000.m2ts")
    data[(entry["sector"] + 10) * rp.SECTOR + 7] ^= 0x40
    with rp.Disc.from_source(lambda s, n: bytes(data[s * rp.SECTOR:(s + n) * rp.SECTOR]), len(data) // rp.SECTOR) as d:
        got = hashes(d)
    assert got["BDMV/STREAM/00000.m2ts"] != WANT["BDMV/STREAM/00000.m2ts"]
    assert {k: v for k, v in got.items() if k != "BDMV/STREAM/00000.m2ts"} == {k: v for k, v in WANT.items() if k != "BDMV/STREAM/00000.m2ts"}


def test_a_short_read_or_a_failing_source_is_an_error_that_names_the_sector():
    data = FIXTURE.read_bytes()
    n = len(data) // rp.SECTOR
    with rp.Disc(FIXTURE) as d:
        entry = next(f for f in d.files if f["path"] == "BDMV/STREAM/00000.m2ts")
    bad = entry["sector"] + 3

    def short(s: int, c: int) -> bytes:
        return data[s * rp.SECTOR:(s + c) * rp.SECTOR][: (bad - s) * rp.SECTOR] if s <= bad < s + c else data[s * rp.SECTOR:(s + c) * rp.SECTOR]

    def failing(s: int, c: int) -> bytes:
        if s <= bad < s + c:
            raise OSError("medium error")
        return data[s * rp.SECTOR:(s + c) * rp.SECTOR]

    for read, words in ((short, f"short read at sector {bad}"), (failing, "failed to read sector")):
        with rp.Disc.from_source(read, n) as d:
            assert d.read("BDMV/index.bdmv") == pat(21, 1234)  # elsewhere still reads
            with pytest.raises(rp.ReelportError) as e:
                d.read("BDMV/STREAM/00000.m2ts")
            assert words in e.value.message and e.value.code == rp.Code.IO
    # a source that is not a disc at all fails to open, and is closed all the same
    closed = []
    with pytest.raises(rp.ReelportError) as e:
        rp.Disc.from_source(lambda s, c: bytes(c * rp.SECTOR), 1000, lambda: closed.append(1))
    assert "no ISO 9660 or UDF" in e.value.message and closed == [1]


def test_a_folder_reads_as_its_files(tmp_path: Path):
    files = {"VIDEO_TS/VIDEO_TS.IFO": pat(31, 4096), "VIDEO_TS/VTS_01_1.VOB": pat(32, 300_000), "AUDIO_TS/x.bin": b""}
    for name, b in files.items():
        (tmp_path / name).parent.mkdir(parents=True, exist_ok=True)
        (tmp_path / name).write_bytes(b)
    with rp.Disc(tmp_path) as d:
        info = d.info()
        assert info["source"] == "folder" and info["layout"] == "dvd" and info["sectors"] is None
        assert {f["path"]: d.read(f["path"]) for f in d.files} == files
        with pytest.raises(rp.ReelportError) as e:
            d.sectors(0)
        assert e.value.code == rp.Code.UNSUPPORTED
    # the VIDEO_TS folder itself reads as that folder of a disc
    with rp.Disc(tmp_path / "VIDEO_TS") as d:
        assert sorted(f["path"] for f in d.files) == ["VIDEO_TS/VIDEO_TS.IFO", "VIDEO_TS/VTS_01_1.VOB"]
        assert d.info()["layout"] == "dvd"


def test_nothing_there_is_not_found_and_a_closed_disc_is_dead(tmp_path: Path):
    with pytest.raises(rp.ReelportError) as e:
        rp.Disc(tmp_path / "missing.iso")
    assert e.value.code == rp.Code.NOT_FOUND
    junk = tmp_path / "junk.iso"
    junk.write_bytes(b"x" * 100_000)
    with pytest.raises(rp.ReelportError) as e:
        rp.Disc(junk)
    assert e.value.code == rp.Code.IO and "no ISO 9660 or UDF" in e.value.message
    d = rp.Disc(FIXTURE)
    h = d.handle
    d.close()
    assert rp.lib().rp_disc_close(h) == rp.Code.HANDLE
    assert rp.lib().rp_disc_json(h, None, 0) == 0


# ---- DVD titles (interface version 13) ------------------------------------------------------------------------------
# fixtures/dvd-tiny.iso: the Rust tests' DVD (disc/dvd_tests.rs): one title set, title 1 three cells of 1.001 s (a chapter
# each), title 2 one cell, English sound and a German subpicture stream, 16:9, the first-play commands jumping to
# title 2. Its VOB sectors carry no pictures, so it is listed and refused here, not played. fixtures/dvd-tiny-marked.iso
# is the same with a sector of title 1 marked scrambled.
TINY = ROOT / "reelport" / "fixtures" / "dvd-tiny.iso"
MARKED = ROOT / "reelport" / "fixtures" / "dvd-tiny-marked.iso"
SENTENCE = "This disc is copy-protected, and Latheport doesn't play protected discs."


def test_a_dvds_titles_chapters_and_tracks_are_listed():
    with rp.Disc(TINY) as d:
        j = d.titles()
    assert (j["layout"], j["first_play_title"], j["default_title"]) == ("dvd", 2, 2)
    t1, t2 = j["titles"]
    # each cell's time is 30 frames at NTSC's 30000/1001 a second
    assert [c["start"] for c in t1["chapters"]] == [0, 1.001, 2.002] and len(t2["chapters"]) == 1
    assert (t1["cells"], t1["sectors"], t2["cells"], t2["sectors"]) == (3, 30, 1, 10)
    assert t1["video"]["aspect"] == "16:9" and t1["video"]["format"] == "NTSC"
    assert [(a["language"], a["format"]) for a in t1["audio"]] == [("en", "AC-3")]
    assert t1["audio"][0]["name"].startswith("English (AC-3")
    assert [s["language"] for s in t1["subpictures"]] == ["de"] and t2["subpictures"] == []


def test_a_title_is_named_by_the_discs_path_and_its_number():
    assert rp.title_path(TINY, 2) == f"{TINY}|title=2"
    assert rp.title_path(rp.title_path(TINY, 2), 1) == f"{TINY}|title=1"
    assert rp.API_VERSION == rp.api_version() == 19


def test_a_disc_marked_scrambled_gets_the_one_sentence_everywhere():
    with rp.Disc(MARKED) as d, pytest.raises(rp.ReelportError) as e:
        d.titles()
    assert (e.value.code, e.value.message) == (rp.Code.PROTECTED, SENTENCE)
    for path in (MARKED, rp.title_path(MARKED, 1)):
        with pytest.raises(rp.ReelportError) as e:
            rp.Player(path, hidden=True, muted=True)
        assert (e.value.code, e.value.message) == (rp.Code.PROTECTED, SENTENCE)
        with pytest.raises(rp.ReelportError) as e:
            rp.probe(path)
        assert (e.value.code, e.value.message) == (rp.Code.PROTECTED, SENTENCE)
    # the control: the same disc unmarked lists its titles
    with rp.Disc(TINY) as d:
        assert len(d.titles()["titles"]) == 2


@pytest.mark.parametrize("swap", [True, False], ids=["disc swapped", "control: same disc"])
def test_a_disc_opened_again_in_the_same_player_is_read_again(tmp_path: Path, swap: bool):
    # A drive's disc can be changed while the player stays open. The session keeps the disc it read while its title
    # plays (14g), but opening a path again reads it anew: here the image's bytes become a Blu-ray's in place (the
    # file stays open, as a drive does), so the DVD title asked for again must be refused, not played from the first
    # read. (Protection needs no such test: a title's sectors are checked on every open.)
    disc = tmp_path / "drive.iso"
    disc.write_bytes(TINY.read_bytes())
    with rp.Player(rp.title_path(disc, 1), hidden=True, muted=True) as p:
        # this disc's VOBs hold no pictures: its playback ends by itself and lets the disc go
        assert p.wait_state(rp.State.ENDED, rp.State.ERROR) in (rp.State.ENDED, rp.State.ERROR)
        if swap:
            with open(disc, "r+b") as f:
                f.write(BD.read_bytes())
            with pytest.raises(rp.ReelportError) as e:
                p.load(rp.title_path(disc, 1))
            assert e.value.code == rp.Code.IO and "holds no DVD-Video" in e.value.message
        else:
            p.load(rp.title_path(disc, 1))


# ---- DVD menus (interface version 14) -------------------------------------------------------------------------------
# The navigation itself is tested in Rust (disc/nav_tests.rs) and on real discs by the release gates; here the calls.
def test_dvd_keys_are_for_a_disc_played_as_a_whole():
    assert [int(k) for k in rp.DvdKey] == list(range(1, 9))
    assert rp.DvdKey["ROOT_MENU"] == rp.DvdKey.ROOT_MENU == 7
    # a title of a disc is played as that title: no menus, so every DVD call says so, and the state is empty
    with rp.Player(rp.title_path(TINY, 1), hidden=True, muted=True) as p:
        for call in (lambda: p.dvd_key("down"), lambda: p.dvd_point(10, 10, activate=True), lambda: p.dvd_menu(3)):
            with pytest.raises(rp.ReelportError) as e:
                call()
            assert e.value.code == rp.Code.UNSUPPORTED and "as a whole" in e.value.message
        assert p.dvd_state() == {}
        # a key or menu that is not one is refused first
        assert rp.lib().rp_dvd_key(p.handle, 99) == rp.lib().rp_dvd_menu(p.handle, 8) == rp.Code.ARG
    with pytest.raises(KeyError):
        rp.DvdKey["SIDEWAYS"]


# ---- Blu-ray (interface version 15) ---------------------------------------------------------------------------------
# fixtures/bd-tiny.iso: the Rust tests' Blu-ray (disc/bd_tests.rs): playlist 00000 joins clips 00001 and 00002 (a
# chapter each), 00001 is the first clip alone, 00002 a copy of 00000, 00003 half a second; title 1 HDMV, title 2
# BD-J; the first-play commands play 00000. Its clips carry no real pictures, so it is listed and probed here, not
# played. fixtures/bd-tiny-protected.iso is the same with AACS/Unit_Key_RO.inf beside BDMV.
BD = ROOT / "reelport" / "fixtures" / "bd-tiny.iso"
BD_PROTECTED = ROOT / "reelport" / "fixtures" / "bd-tiny-protected.iso"


def test_a_blu_rays_playlists_are_listed_with_copies_and_short_ones_folded():
    with rp.Disc(BD) as d:
        j = d.titles()
    assert (j["layout"], j["names"], j["navigation"], j["first_play"], j["main"]) == ("bluray", "bdmv", "bd-j", 0, 0)
    assert [t["bdj"] for t in j["titles"]] == [False, True]
    pl = {p["number"]: p for p in j["playlists"]}
    assert sorted(pl) == [0, 1, 2, 3]
    assert (pl[0]["items"], pl[0]["clips"]) == (2, ["00001", "00002"])
    assert pl[0]["seconds"] == pytest.approx(2 * pl[1]["seconds"], abs=1e-3)
    assert len(pl[0]["chapters"]) == 2 and pl[0]["chapters"][0] == 0
    # under 20 s every one is short, and the copy of 00000 says so
    assert (pl[0]["folded"], pl[2]["folded"], pl[3]["folded"]) == ("short", "same as 0", "short")
    assert j["list"] == []


def test_a_playlist_is_named_by_the_discs_path_and_its_number():
    assert rp.playlist_path(BD, 3) == f"{BD}|playlist=3"
    assert rp.playlist_path(rp.playlist_path(BD, 3), 1) == f"{BD}|playlist=1"
    info = rp.probe(rp.playlist_path(BD, 0))
    assert info["container"] == "Blu-ray"
    with rp.Disc(BD) as d:
        seconds = {p["number"]: p["seconds"] for p in d.titles()["playlists"]}
    # the stream's length (both clips, run on as one) is the playlist's within a few pictures
    assert info["duration"] == pytest.approx(seconds[0], abs=0.1)
    assert rp.probe(rp.playlist_path(BD, 1))["duration"] == pytest.approx(seconds[1], abs=0.1)
    assert len(info["chapters"]) == 2
    with pytest.raises(rp.ReelportError) as e:
        rp.probe(rp.playlist_path(BD, 9))
    assert e.value.code in (rp.Code.NOT_FOUND, rp.Code.IO)


def test_a_blu_ray_with_protection_files_gets_the_one_sentence_everywhere():
    with rp.Disc(BD_PROTECTED) as d, pytest.raises(rp.ReelportError) as e:
        d.titles()
    assert (e.value.code, e.value.message) == (rp.Code.PROTECTED, SENTENCE)
    for path in (BD_PROTECTED, rp.playlist_path(BD_PROTECTED, 0)):
        with pytest.raises(rp.ReelportError) as e:
            rp.Player(path, hidden=True, muted=True)
        assert (e.value.code, e.value.message) == (rp.Code.PROTECTED, SENTENCE)
        with pytest.raises(rp.ReelportError) as e:
            rp.probe(path)
        assert (e.value.code, e.value.message) == (rp.Code.PROTECTED, SENTENCE)
    # the control: the same disc without the file lists its playlists
    with rp.Disc(BD) as d:
        assert len(d.titles()["playlists"]) == 4
