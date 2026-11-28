"""Regenerate the desktop icons with Pillow and Xcode's asset compiler."""
import json
import subprocess
import tempfile
from pathlib import Path

from PIL import Image, ImageDraw


ASSETS = Path(__file__).resolve().parents[1] / "assets"
SIZES = (16, 24, 32, 48, 64, 128, 256, 512, 1024)


def main():
    with Image.open(ASSETS / "zet-artwork.jpg") as source:
        canvas = source.convert("RGBA")
    # The artwork already has a rounded teal rim and padding. Clear only the connected
    # black matte outside the rim, allowing for JPEG noise around its edge.
    ImageDraw.floodfill(canvas, (0, 0), (0, 0, 0, 0), thresh=90)
    alpha = canvas.getchannel("A")
    icons = {}
    for n in SIZES:
        icon = canvas.resize((n, n), Image.Resampling.LANCZOS)
        # Filter silhouette coverage separately to avoid ringing in transparent corners.
        icon.putalpha(alpha.resize((n, n), Image.Resampling.BILINEAR))
        icons[n] = icon

    icons[256].save(ASSETS / "zet.png")
    windows_sizes = [n for n in SIZES if n <= 256]
    icons[256].save(ASSETS / "zet.ico", sizes=[(n, n) for n in windows_sizes],
                    append_images=[icons[n] for n in windows_sizes])
    with tempfile.TemporaryDirectory() as tmp:
        catalog = Path(tmp) / "Icons.xcassets"
        iconset = catalog / "zet.appiconset"
        iconset.mkdir(parents=True)
        info = {"author": "xcode", "version": 1}
        (catalog / "Contents.json").write_text(json.dumps({"info": info}))
        images = []
        for n in (16, 32, 128, 256, 512):
            for scale in (1, 2):
                suffix = "@2x" if scale == 2 else ""
                filename = f"icon_{n}x{n}{suffix}.png"
                icons[n * scale].save(iconset / filename)
                images.append({"idiom": "mac", "size": f"{n}x{n}", "scale": f"{scale}x",
                               "filename": filename})
        (iconset / "Contents.json").write_text(json.dumps({"images": images, "info": info}))
        # Finder uses the named catalog icon at small sizes. Keep the full standalone ICNS too.
        subprocess.run(["xcrun", "actool", catalog, "--platform", "macosx",
                        "--minimum-deployment-target", "13.0", "--app-icon", "zet",
                        "--standalone-icon-behavior", "all", "--compile", ASSETS,
                        "--output-partial-info-plist", Path(tmp) / "icon.plist"], check=True)


if __name__ == "__main__":
    main()
