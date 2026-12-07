"""Draws icon.png and icon.ico (same shapes as icon.svg). Needs Pillow.
Coordinates are multiples of 4, so edges are sharp at 16 pixels too."""
import io, os, struct
from PIL import Image, ImageDraw

os.chdir(os.path.dirname(os.path.abspath(__file__)))
S = 32
img = Image.new("RGBA", (64 * S, 64 * S), (0, 0, 0, 0))
d = ImageDraw.Draw(img)
for x, y, w, h, r, c in [(8, 12, 48, 48, 11, "#1769BA"), (20, 4, 24, 12, 5, "#85B7EB"), (16, 24, 32, 24, 7, "#fff"),
                         (19.5, 31.5, 9, 9, 4.5, "#042C53"), (35.5, 31.5, 9, 9, 4.5, "#042C53")]:
    d.rounded_rectangle([x * S, y * S, (x + w) * S - 1, (y + h) * S - 1], r * S, fill=c)
size = lambda n: img.resize((n, n), Image.Resampling.BOX)
size(256).save("icon.png", optimize=True)

entries = []
for n in (16, 20, 24, 32, 40, 48, 64, 256):
    b = io.BytesIO()
    size(n).save(b, "ICO", sizes=[(n, n)], bitmap_format="png" if n == 256 else "bmp")
    b = b.getvalue()
    entries.append((b[6:18], b[22:]))  # its only directory entry and image
at = 6 + 16 * len(entries)
with open("icon.ico", "wb") as f:
    f.write(struct.pack("<3H", 0, 1, len(entries)))
    for e, data in entries:
        f.write(e + struct.pack("<I", at))
        at += len(data)
    for _, data in entries:
        f.write(data)
