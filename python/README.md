# reelport for Python

Plays sound and video from Python: a thin `ctypes` wrapper over reelport, a media library with its own readers and decoders. On Windows, and on Linux without a window of its own. The wheel for 64-bit Windows has the library built in:

```
pip install https://github.com/crisptech/reelport/releases/download/v0.1.0/reelport-0.1.0-py3-none-win_amd64.whl
```

```python
import reelport

with reelport.Player("film.mkv") as p:
    p.wait_state(reelport.State.ENDED, timeout=600)
```

WMV, DV, Xvid, DNxHR and some other formats need FFmpeg: `reelport.set_ffmpeg(r"C:\path\to\ffmpeg.exe")`.

The rest of the package, building on Linux and what plays: [github.com/crisptech/reelport](https://github.com/crisptech/reelport).
