"""Build the arm64-v8a AAR with a JDK (11+) and an Android SDK platform."""
import argparse
import io
from pathlib import Path
import struct
import subprocess
import tempfile
from zipfile import ZipFile, ZIP_DEFLATED


def verify(lib):
    data = lib.read_bytes()
    if (data[:6] != b"\x7fELF\x02\x01" or
            struct.unpack_from("<HH", data, 16) != (3, 183)):
        raise ValueError("expected a little-endian AArch64 shared object")
    base, = struct.unpack_from("<Q", data, 32)
    stride, count = struct.unpack_from("<HH", data, 54)
    loaded = 0
    for i in range(count):
        offset = base + i * stride
        kind, = struct.unpack_from("<I", data, offset)
        if kind == 1:
            alignment, = struct.unpack_from("<Q", data, offset + 48)
            if alignment < 16384:
                raise ValueError("use a toolchain supporting 16 KiB pages")
            loaded += 1
    if not loaded:
        raise ValueError("no loadable segments")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--android-jar", type=Path, required=True)
    parser.add_argument("--library", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    verify(args.library)
    src = Path(__file__).resolve().parent
    jar = io.BytesIO()
    with tempfile.TemporaryDirectory() as tmp:
        subprocess.run(["javac", "--release", "8", "-encoding", "UTF-8",
                        "-cp", str(args.android_jar), "-d", tmp,
                        str(src / "NativeAssets.java")], check=True)
        with ZipFile(jar, "w", ZIP_DEFLATED) as classes:
            for path in sorted(Path(tmp).rglob("*.class")):
                classes.write(path, path.relative_to(tmp).as_posix())
    args.output.parent.mkdir(exist_ok=True, parents=True)
    with ZipFile(args.output, "x", ZIP_DEFLATED) as aar:
        aar.write(src / "AndroidManifest.xml", "AndroidManifest.xml")
        aar.write(src / "proguard.txt", "proguard.txt")
        aar.writestr("classes.jar", jar.getvalue())
        aar.writestr("R.txt", "")
        aar.write(args.library, "jni/arm64-v8a/libinfinite_native_assets.so")


if __name__ == "__main__":
    main()
