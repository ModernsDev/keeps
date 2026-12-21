import plistlib
import shutil
import subprocess
import sys
from pathlib import Path

KEEP_SHARE = {
    "darktable/darktablerc", "darktable/kernels", "darktable/noiseprofiles.json",
    "darktable/rawspeed", "darktable/wb_presets.json", "doc", "lensfun",
    # darktable-cli tries to create a missing locale directory even for --version in a read-only app.
    "locale/en",
}


def linked_libraries(binary, lib):
    output = subprocess.run(["otool", "-L", str(binary)], check=True, capture_output=True, text=True).stdout
    for line in output.splitlines()[1:]:
        name = line.split(" (")[0].strip()
        if name.startswith(("/usr/lib/", "/System/")):
            continue
        matches = [path for path in (lib / Path(name).name, lib / "darktable" / Path(name).name) if path.exists()]
        if not matches:
            raise RuntimeError(f"{binary} links missing library {name}")
        yield matches[0]


def trim(app):
    contents = app / "Contents"
    lib = contents / "Resources/lib"
    share = contents / "Resources/share"
    plugins = lib / "darktable/plugins"
    cli = contents / "MacOS/darktable-cli"
    keep = {cli, plugins / "imageio/format/libjpeg.so", plugins / "imageio/storage/libdisk.so", *plugins.glob("*.so")}
    pending = list(keep)
    while pending:
        for library in linked_libraries(pending.pop(), lib):
            # Keep both the alias named by the load command and its target.
            for path in (library, library.resolve()):
                if path not in keep:
                    keep.add(path)
                    pending.append(path)
    for name in KEEP_SHARE:
        path = share / name
        if not path.exists():
            raise RuntimeError(f"darktable resource missing: {path}")
        keep.update(path.rglob("*") if path.is_dir() else [path])

    for directory in (contents / "MacOS", lib, share):
        for path in sorted(directory.rglob("*"), key=lambda item: len(item.parts), reverse=True):
            if path.is_dir() and not path.is_symlink():
                if not any(path.iterdir()):
                    path.rmdir()
            elif path not in keep:
                path.unlink()
    shutil.rmtree(contents / "Resources/etc")

    # codesign requires the bundle's main executable to exist.
    info = contents / "Info.plist"
    properties = plistlib.loads(info.read_bytes())
    properties["CFBundleExecutable"] = cli.name
    info.write_bytes(plistlib.dumps(properties))


if __name__ == "__main__":
    trim(Path(sys.argv[1]).resolve())
