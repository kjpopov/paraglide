"""Fetch a fixed sample of ScreenSpot-v2 desktop items (Apache-2.0) into poc/data/.

Reads only the needed PNGs out of the 1.3 GB image zip with HTTP range requests.
Usage: python3 -I poc/scripts/fetch_screenspot.py [N]   (default 50)
"""

import io
import json
import random
import sys
import urllib.request
import zipfile
from pathlib import Path

BASE = "https://huggingface.co/datasets/OS-Copilot/ScreenSpot-v2/resolve/main/"
DATA = Path(__file__).resolve().parent.parent / "data"


class RemoteFile(io.RawIOBase):
    """Seekable read-only view of a URL, via Range requests."""

    def __init__(self, url):
        self.url = url
        with urllib.request.urlopen(urllib.request.Request(url, method="HEAD")) as r:
            self.size = int(r.headers["Content-Length"])
            self.url = r.url  # follow the redirect once
        self.pos = 0

    def seekable(self):
        return True

    def readable(self):
        return True

    def seek(self, off, whence=0):
        self.pos = {0: off, 1: self.pos + off, 2: self.size + off}[whence]
        return self.pos

    def tell(self):
        return self.pos

    def readinto(self, b):
        if self.pos >= self.size:
            return 0
        end = min(self.pos + len(b), self.size) - 1
        req = urllib.request.Request(self.url, headers={"Range": f"bytes={self.pos}-{end}"})
        with urllib.request.urlopen(req) as r:
            data = r.read()
        b[: len(data)] = data
        self.pos += len(data)
        return len(data)


def main():
    n = int(sys.argv[1]) if len(sys.argv) > 1 else 50
    items = json.loads((DATA / "screenspot_desktop_v2.json").read_text())
    rng = random.Random(1)
    # Half text targets, half icons; the shuffle mixes Windows and macOS.
    text = [i for i in items if i["data_type"] == "text"]
    icon = [i for i in items if i["data_type"] == "icon"]
    rng.shuffle(text)
    rng.shuffle(icon)
    sample = text[: n // 2] + icon[: n - n // 2]

    img_dir = DATA / "screenspot"
    img_dir.mkdir(exist_ok=True)
    zf = zipfile.ZipFile(io.BufferedReader(RemoteFile(BASE + "screenspotv2_image.zip"), 1 << 20))
    names = {Path(z).name: z for z in zf.namelist()}
    for item in sample:
        out = img_dir / item["img_filename"]
        if not out.exists():
            out.write_bytes(zf.read(names[item["img_filename"]]))
        print("ok", item["img_filename"])

    rows = [
        {
            "image": f"screenspot/{i['img_filename']}",
            "instruction": i["instruction"],
            "bbox": i["bbox"],  # x, y, w, h in image pixels
            "kind": i["data_type"],
            "os": i["data_source"],
        }
        for i in sample
    ]
    (DATA / "accuracy.json").write_text(json.dumps(rows, indent=1))
    print(f"{len(rows)} items -> poc/data/accuracy.json")


if __name__ == "__main__":
    main()
