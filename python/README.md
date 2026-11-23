# reelport for Python

A thin `ctypes` wrapper around `reelport.dll` (the C interface in `reelport/reelport.h`). Windows only.

```python
import reelport

with reelport.Player("film.mkv") as p:
    p.speed = 1.5
    p.eq_preset("rock")
    for ev in p.events(timeout=10):
        if ev.kind == reelport.EventKind.EOF:
            break
```

Where the DLL comes from, first match wins: the `REELPORT_DLL` environment variable, `reelport.dll` next to
this package (a wheel), then the repository's `target/release/reelport.dll` (an editable install).

Events are read by a Python thread that waits in `rp_next_event` (the GIL is let go while it waits), never by a
callback from reelport's own threads, so closing a player cannot deadlock on the GIL. `Player.on_event(fn)`
calls `fn` on that thread.

Tests: `pytest` in this folder (they play the small test files in `reelport/fixtures`, muted and in hidden
windows).
