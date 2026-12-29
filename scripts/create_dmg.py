"""Create a macOS disk image, retrying only transient hdiutil resource contention."""

import os
import subprocess
import sys
import time


def create_dmg(volume, source, image_format, output):
    command = [
        "/usr/bin/hdiutil", "create", "-volname", volume, "-srcfolder", source,
        "-ov", "-format", image_format, output,
    ]
    for delay in (1, 2, 4, None):
        result = subprocess.run(command, env=dict(os.environ, LC_ALL="C"), stderr=subprocess.PIPE)
        sys.stderr.buffer.write(result.stderr)
        if result.returncode == 0 or delay is None or b"Resource busy" not in result.stderr:
            return result.returncode
        print(f"hdiutil create busy, retrying in {delay}s", file=sys.stderr, flush=True)
        time.sleep(delay)


if __name__ == "__main__":
    sys.exit(create_dmg(*sys.argv[1:]))
