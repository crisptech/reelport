# Discs

DVD and Blu-ray discs as images, folders or drives. Protected discs are not played.

A DVD or Blu-ray disc opens as a tree of files (`rp_disc_open`; Python `reelport.Disc`): an image file (`.iso`), a
folder laid out as a disc's files (`VIDEO_TS` or `BDMV` and what is beside it), or a drive or volume read as raw
sectors (`\\.\X:`, or `\\?\Volume{...}` with no trailing backslash). Its files are listed (`rp_disc_json`: path, size,
the sector each starts at, the file system, the label, whether it is laid out as a DVD or a Blu-ray disc) and read by
path (`rp_disc_read`).

A DVD's titles play (see [DVD titles](#dvd-titles)), and so does a DVD as a whole, menus and all (see "DVD menus"),
and so do a Blu-ray or AVCHD disc's playlists (see "Blu-ray").

## The block source

Every disc but a folder is read only through a block source: sectors of 2,048 octets by number, and how many there
are. reelport has three: an image file, a drive or volume (Windows' own file calls, unbuffered, every read aligned to
the device's sector size), and one the host supplies (`rp_disc_open_source`).

A host's source is an `rp_block_source`: an opaque context, the sector count, a `read(ctx, sector, count, buf)`
callback that fills `count * 2048` octets and returns how many sectors it read, and an optional `close(ctx)`. reelport
asks for at most 256 sectors a call, one call at a time, never past the sector count, and calls `close` once when the
disc is closed (also when opening fails). In Python:

```python
import os
import reelport

f = open("disc.iso", "rb")

def read(sector, count):
    f.seek(sector * reelport.SECTOR)
    return f.read(count * reelport.SECTOR)

sectors = os.path.getsize("disc.iso") // reelport.SECTOR
with reelport.Disc.from_source(read, sectors, close=f.close) as d:
    ifo = d.read("VIDEO_TS/VIDEO_TS.IFO")
```

A read error names the sector, and a short read (fewer sectors than asked) is an error, never a wait.
`rp_disc_sectors` reads sectors straight from a disc's source.

## The file systems

- **UDF**, from ECMA-167 3rd edition and public descriptions of the OSTA parts: 1.02 (DVDs) to 2.50 and 2.60 (Blu-ray
  discs), with the metadata partition of 2.50 and its mirror (read when the main metadata file is damaged); File
  Entries and Extended File Entries; short, long and extended allocation descriptors, chains of allocation extent
  descriptors, data recorded inside the entry; files over 4 GB in many extents; names in OSTA CS0 (8-bit and
  16-bit). Every descriptor's tag is checked (checksum, CRC, its own place). Sparable partitions are read as written
  (their sparing tables are not read); virtual partitions (a VAT, written a packet at a time) are refused.
- **ISO 9660**, from ECMA-119: the primary hierarchy, or the Joliet one (UCS-2 names) when the disc has it; files in
  several extents, extended attribute records, interleaved files.
- A disc with both (a DVD's UDF bridge) is read as UDF; `RP_DISC_ISO9660` reads its ISO 9660 side instead. When the
  UDF side can't be read the ISO 9660 side is, and a note says so.

A damaged disc gives an error or, for the parts that are damaged, notes in `rp_disc_json`: a folder inside itself, a
chain of allocation extents, indirect entries or descriptor pointers that goes round, a file whose entry can't be
read: each is left out and said. Folders deeper than 256 levels, more than a million files and folders, and folders
over 64 MB are left out too.

## DVD titles

A DVD's titles play wherever a path is taken (`rp_open`, `rp_load`, `rp_probe_json`, `rp_strip`,
`rp_decode_frames`; Python `Player`, `probe`, `strip`). A title is named by the disc's path, then `|title=` and its
number: `D:\movie.iso|title=2` (`|` can't be in a Windows file name; Python `reelport.title_path(disc, 2)`). The
disc's path is a folder holding `VIDEO_TS`, the `VIDEO_TS` folder, its `VIDEO_TS.IFO`, an image file or a drive. The
disc's path alone, given to `rp_open` or `rp_load`, plays the disc as a whole with its menus (see "DVD menus"
below); elsewhere (`rp_probe_json`, `rp_strip`, `rp_decode_frames`) it takes the title the disc starts with, when its
first-play commands jump to a title, else title 1.

- **The information files**, read from public descriptions of the DVD-Video layout (the dvd.sourceforge.net
  `dvdinfo` pages on the IFO files, program chains, NAV packs and VM instructions, and ITU-T H.222.0 for the PES
  header): the title table, each title set's chapter table, program chains (programs, cells, their playback and
  position tables, the sound and subpicture stream tables), the cell address table, the time map, and the video,
  sound and subpicture attributes. A damaged `.IFO` is read from its `.BUP`; when both are damaged the title set's
  titles say why and the rest of the disc still lists. Every table is bounds-checked: a damaged file ends in an
  error, never a crash.
- **A title plays as its cells**: the cells' sectors in program chain order, across the title set's VOB files, read
  as one MPEG program stream by reelport's own reader, so nothing changes where cells or VOB files meet. A title of
  several angles plays its first angle.
- **Tracks** are named from the information file ("English (AC-3, 2 channels)", "French (LPCM, 2 channels)"), the
  picture is shown at the disc's aspect (4:3 or 16:9: a 720 x 480 16:9 title shows at 853 x 480), and chapters are
  the disc's (`rp_chapter_count`, "Chapter 1", ...).
- **Chapters and titles**: `rp_chapter(n)` (Python `chapter`) goes to a chapter's first picture, `rp_chapter_next`,
  and `rp_chapter_prev`, which within 1 s of a chapter's start goes to the chapter before, else to this chapter's
  start. `rp_title(n)` plays another title of the disc, `rp_titles_json` lists them with the one playing, and
  `rp_disc_titles_json` (Python `Disc.titles()`) lists a disc's titles without playing: lengths, chapters, cells,
  angles, video format and aspect, sound and subpicture languages and names, the first-play title. A seek starts
  from the title's time map. `rp_stats` gives `"disc"` (the title and chapter playing, the format, aspect, label).
- **Protected discs**: a disc whose sectors are marked scrambled is not played. Opening any of its titles, listing
  them or probing one fails with `RP_E_PROTECTED` (-16, Python `Code.PROTECTED`) and the sentence "This disc is
  copy-protected, and Latheport doesn't play protected discs."

## DVD menus

`rp_open` or `rp_load` of a DVD's own path (no `|title=`) plays the disc as a player does: its first-play commands,
then its menus and titles as the disc's commands say, each part loaded in the same window. Python:
`reelport.Player(r"D:\movie.iso")`.

- **The navigation**, from the public description of the DVD-Video virtual machine (the dvd.sourceforge.net `dvdinfo`
  pages on VM instructions, system registers, program chains and PCI packets): 16 general and 24 system registers; the
  commands before and after each program chain, a cell's command at its end and a button's when it is activated
  (links, jumps, calls to a menu with a resume point, register sets and swaps, compares, arithmetic, the navigation
  timer); the VMG's and each title set's menus (title, root, subpicture, audio, angle, chapter); cell and program
  chain stills, timed or held until a key.

  The parental level is a register only: nothing is locked. Sound and subpicture streams follow the registers the
  commands set.
- **Buttons** come from each NAV pack's highlight information: rectangles, neighbours, the colours and contrast for
  selected and activated, commands, buttons that act when selected, and buttons the disc selects or activates
  itself. The selected button is drawn over the menu's subpicture in its colours.
- **Keys**: `rp_dvd_key` (`RP_DVD_UP`, `DOWN`, `LEFT`, `RIGHT`, `ACTIVATE`, `TITLE_MENU`, `ROOT_MENU`, `RESUME`;
  activate with no buttons goes on past a still), `rp_dvd_point` (the button under a point of the picture, selected
  or activated), `rp_dvd_menu` (menu 2 to 7). Each is done before it returns. `rp_stats`' `"disc"` has `"nav"`:
  the domain, title, chapter, selected button, the registers, whether a still holds and a place to resume is kept.
- **Commands that go round** without showing a picture (10,000 commands, or 256 program chains and links) stop the
  disc with that error instead of hanging; so do commands that name what the disc doesn't have.

## Blu-ray

A Blu-ray or AVCHD disc's playlists play wherever a path is taken (`rp_open`, `rp_load`, `rp_probe_json`,
`rp_strip`, `rp_decode_frames`; Python `Player`, `probe`, `strip`). A playlist is named by the disc's path, then
`|playlist=` and its file's number: `D:\film.iso|playlist=3` plays `BDMV\PLAYLIST\00003.mpls` (Python
`reelport.playlist_path(disc, 3)`). The disc's path is a folder holding `BDMV`, the `BDMV` folder, its `index.bdmv`,
an image file or a drive; alone, it plays the playlist the disc's first-play commands play, else the main feature.

- **The disc's files**, read from public descriptions of the BDMV layout (the `lw/BluRay` wiki on GitHub: index,
  movie objects, navigation commands, playlists, play items, marks, sub-paths, stream tables, clip information,
  entry-point maps; the Bdinfo MPLS page on Wikibooks): `index.bdmv` (first play, top menu, titles, HDMV or BD-J),
  `MovieObject.bdmv` (the HDMV commands), the playlists (play items, sub-paths, marks, each item's stream table) and
  the clip information (stream types and languages, STC sequences, the entry-point map). AVCHD's short names
  (`INDEX.BDM`, `MOVIEOBJ.BDM`, `.MPL`, `.CPI`, `.MTS`) are read as the long ones; a damaged file is read from
  `BDMV\BACKUP`. Every field is bounds-checked: a damaged file ends in an error, never a crash.
- **A playlist plays as one stream**: its items' runs of their clips in order, read as one MPEG transport stream by
  reelport's own reader. Where the next item's clock doesn't run on from the last, its time stamps are moved so it
  does; the continuity counters are carried across the join, so nothing is lost or shown twice where clips meet.
- **The HDMV commands** run as a player runs them (4,096 general and 128 player registers, branches, compares, sets,
  jumps and calls between objects and titles), from the first play to the first playlist they play; 10,000 commands
  without a playlist end in an error. `rp_title(n)` plays the playlist title n's commands play.
- **The title list** (`rp_disc_titles_json` "list"): the playlists longest first, the main feature first, copies of
  another playlist ("same as N") and playlists under 20 s ("short") folded. BD-J titles never run: a disc whose menus
  are BD-J gets the title list instead.
- **Tracks and chapters**: sound and subtitle tracks are named from the stream table ("English (AC-3, stereo)"),
  chapters are the playlist's entry marks, and a seek starts from the clips' entry-point maps. `rp_playlist(n)`
  (Python `Player.playlist`) plays another playlist; `rp_stats` gives `"disc"` (the playlist, item, clip and chapter
  playing). A Blu-ray's own LPCM sound tracks play too (see "Blu-ray LPCM" under MPEG transport streams).
- **Not yet**: HDMV menus (interactive graphics), the commands after a playlist ends (the disc's
  path plays its first playlist, then ends), a playlist's other angles and sub-paths (listed, not played).
- **Protected discs**: a disc with an `AACS` or `BDSVM` folder is not played. Opening, listing or probing it fails with
  `RP_E_PROTECTED` and the sentence "This disc is copy-protected, and Latheport doesn't play protected discs."
