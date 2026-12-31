#!/usr/bin/env python3
"""Builds the programs, puts them in an archive for people to download, and
tries out what is in it. The result is for the system that this runs on.

    python3 scripts/package.py          the archive goes to target/packages

Needs only Python 3.9 and what is needed to build 0101.
"""

import contextlib
import faulthandler
import hashlib
import html
import json
import os
import platform
import plistlib
import re
import shutil
import signal
import struct
import subprocess
import sys
import tarfile
import tempfile
import time
import zipfile
import zlib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
# For the terminal. Each is a package of the same name.
PROGRAMS = ["zero1-node", "zero1-wallet", "zero1-miner"]
# The one with a window: its package, its program, and its name for people.
APP_PACKAGE, APP_PROGRAM, APP = "zero1-app", "zero1", "0101"
OUTPUT = ROOT / "target" / "packages"
NAMES = {
    "x86_64-pc-windows-msvc": "windows-x64",
    "aarch64-apple-darwin": "macos-apple-silicon",
    "x86_64-apple-darwin": "macos-intel",
    "x86_64-unknown-linux-gnu": "linux-x64",
    "aarch64-unknown-linux-gnu": "linux-arm64",
}
# What a system without any extra software has.
LINUX_LIBRARIES = r"linux-vdso|ld-linux|lib(c|m|dl|rt|pthread|gcc_s|stdc\+\+)\.so"
MAC_LIBRARIES = r"/usr/lib/|/System/Library/"
MAC_VERSION = "11.0"
LICENSE_FILE = re.compile(r"(licen[cs]e|copying|copyright|notice|unlicense)", re.IGNORECASE)


def output_of(*command):
    return subprocess.run(command, cwd=ROOT, check=True, stdout=subprocess.PIPE).stdout.decode()


def build(target):
    environment = dict(os.environ)
    if "windows" in target:
        # Otherwise people first have to install Microsoft's runtime library.
        environment["RUSTFLAGS"] = "-C target-feature=+crt-static"
    if "apple" in target:
        environment["MACOSX_DEPLOYMENT_TARGET"] = MAC_VERSION
    packages = [word for package in [*PROGRAMS, APP_PACKAGE] for word in ("-p", package)]
    # Naming the target keeps these files apart from those of other builds.
    command = ["cargo", "build", "--release", "--locked", "--target", target, *packages]
    subprocess.run(command, cwd=ROOT, env=environment, check=True)
    ending = ".exe" if "windows" in target else ""
    folder = ROOT / "target" / target / "release"
    programs = [folder / (program + ending) for program in PROGRAMS]
    return programs, folder / (APP_PROGRAM + ending)


def mac_icon():
    """A lit window, like `icon` in crates/app/src/look.rs, in Apple's file format."""
    size, plum, lemon = 512, bytes([0x34, 0x10, 0x20]), bytes([0xFF, 0xE0, 0x8A])
    panes = [any(start <= at < start + 160 for start in (64, 288)) for at in range(size)]
    lit = b"\0" + b"".join(lemon if pane else plum for pane in panes)
    dark = b"\0" + plum * size

    def chunk(kind, data):
        checksum = struct.pack(">I", zlib.crc32(kind + data))
        return struct.pack(">I", len(data)) + kind + data + checksum

    header = struct.pack(">IIBBBBB", size, size, 8, 2, 0, 0, 0)
    pixels = zlib.compress(b"".join(lit if pane else dark for pane in panes))
    png = chunk(b"IHDR", header) + chunk(b"IDAT", pixels) + chunk(b"IEND", b"")
    png = b"\x89PNG\r\n\x1a\n" + png
    # "ic09" stands for a picture of 512 by 512.
    picture = b"ic09" + struct.pack(">I", len(png) + 8) + png
    return b"icns" + struct.pack(">I", len(picture) + 8) + picture


def add_app(target, version, app, folder):
    """Puts the program with the window where people find it."""
    if "apple" not in target:
        shutil.copy2(app, folder / (APP + app.suffix))
        return
    # Opened as a plain file, macOS would start it in a terminal.
    bundle = folder / f"{APP}.app"
    contents = bundle / "Contents"
    (contents / "MacOS").mkdir(parents=True)
    (contents / "Resources").mkdir()
    shutil.copy2(app, contents / "MacOS")
    (contents / "Resources/icon.icns").write_bytes(mac_icon())
    about = {
        "CFBundleDisplayName": APP,
        "CFBundleExecutable": app.name,
        "CFBundleIconFile": "icon",
        "CFBundleIdentifier": "io.github.kshot3000.zero1",
        "CFBundleName": APP,
        "CFBundlePackageType": "APPL",
        "CFBundleShortVersionString": version,
        "CFBundleVersion": version,
        "LSMinimumSystemVersion": MAC_VERSION,
        "NSHighResolutionCapable": True,
    }
    (contents / "Info.plist").write_bytes(plistlib.dumps(about))
    # This names no author. It only lets the system see that the files belong together.
    subprocess.run(["codesign", "--force", "--sign", "-", bundle], check=True)
    subprocess.run(["codesign", "--verify", "--strict", bundle], check=True)


def randomx_authors():
    """Its license file names only the first of them."""
    found = set()
    source = ROOT / "crates/randomx/vendor/RandomX/src"
    for path in source.rglob("*"):
        if path.is_file() and "tests" not in path.relative_to(source).parts:
            text = path.read_text(encoding="utf-8", errors="replace")
            # Some name the authors in the line below.
            for match in re.finditer(r"^\W*(Copyright .*\d{4}(?:$\n.+|.+))$", text, re.MULTILINE):
                words = re.sub(r"\n\W*", " ", match.group(1)).split()
                found.add(" ".join(words))
    if not found:
        sys.exit("the authors of RandomX cannot be found")
    return "Parts of it:\n\n" + "\n".join(sorted(found))


def rust_licenses():
    """What Rust itself says about its standard library, which is in every program."""
    path = Path(output_of("rustc", "--print", "sysroot").strip())
    text = (path / "share/doc/rust/COPYRIGHT-library.html").read_text(encoding="utf-8")
    text = re.sub(r"<(style|head)\b.*?</\1>", "", text, flags=re.DOTALL)
    text = html.unescape(re.sub(r"<[^>]+>", "", text))
    text = "\n".join(line.rstrip() for line in text.splitlines())
    return re.sub(r"\n{3,}", "\n\n", text).strip()


def without_license_file(package, permission):
    """What to say about a package that names its license but leaves the text out."""
    name, license = package["name"], package["license"]
    authors = ", ".join(package["authors"]) or f"the contributors of {package['repository']}"
    if " AND " in license:
        sys.exit(f"{name} comes without its license")
    if "Apache-2.0" in license:
        note = "Used under the Apache License 2.0, which is at the top of this file."
    elif license == "MIT":
        note = "\n\n" + permission
    elif license == "BSL-1.0":
        # It asks for its text only next to source code.
        note = "The license is at https://www.boost.org/LICENSE_1_0.txt"
    else:
        sys.exit(f"{name} comes without its license")
    return f"By {authors}. {note}"


def licenses(target):
    """The licenses of everything that ends up in the programs."""
    metadata = json.loads(
        output_of("cargo", "metadata", "--format-version=1", "--locked", "--filter-platform", target)
    )
    packages = {package["id"]: package for package in metadata["packages"]}
    needs = {
        node["id"]: [
            dependency["pkg"]
            for dependency in node["deps"]
            if any(kind["kind"] is None for kind in dependency["dep_kinds"])
        ]
        for node in metadata["resolve"]["nodes"]
    }
    ours = [*PROGRAMS, APP_PACKAGE]
    waiting = [id for id, package in packages.items() if package["name"] in ours]
    included = set()
    while waiting:
        id = waiting.pop()
        if id not in included:
            included.add(id)
            waiting.extend(needs[id])

    def read(path):
        return path.read_text(encoding="utf-8", errors="replace").strip()

    mit, apache = read(ROOT / "LICENSE-MIT"), read(ROOT / "LICENSE-APACHE")
    # The same words with other authors.
    permission = mit[mit.index("Permission is hereby granted") :]
    randomx = read(ROOT / "crates/randomx/vendor/RandomX/LICENSE")
    parts = [
        ("0101 (MIT or Apache-2.0, whichever you prefer)", [mit, apache]),
        ("RandomX (BSD-3-Clause)", [randomx, randomx_authors()]),
        (
            "The words of the backup phrase, from BIP 39 (MIT)",
            [
                "By Marek Palatinus, Pavol Rusnak, Aaron Voisine and Sean Bowe. See\n"
                "https://github.com/bitcoin/bips/blob/master/bip-0039.mediawiki",
                permission,
            ],
        ),
        ("The font Archivo (OFL-1.1)", [read(ROOT / "crates/app/fonts/OFL.txt")]),
    ]
    others = [packages[id] for id in included if packages[id]["source"]]
    for package in sorted(others, key=lambda package: (package["name"], package["version"])):
        folder = Path(package["manifest_path"]).parent
        files = sorted(path for path in folder.iterdir() if LICENSE_FILE.match(path.name))
        texts = [read(path) for path in files if path.is_file()]
        if not texts:
            texts = [without_license_file(package, permission)]
        title = f"{package['name']} {package['version']} ({package['license']})"
        parts.append((title, texts))
    # Last, because it is longer than all others together.
    parts.append(("The Rust standard library (MIT or Apache-2.0)", [rust_licenses()]))
    line = "=" * 78
    return "\n\n".join(
        f"{line}\n{title}\n{line}\n\n" + "\n\n".join(texts) for title, texts in parts
    )


def check_libraries(target, program):
    """People should not have to install anything else."""
    if "linux" in target:
        found = [line.strip() for line in output_of("ldd", program).splitlines()]
        extra = [line for line in found if not re.search(LINUX_LIBRARIES, line)]
    elif "apple" in target:
        found = [line.strip() for line in output_of("otool", "-L", program).splitlines()[1:]]
        extra = [line for line in found if not re.match(MAC_LIBRARIES, line)]
    else:
        contents = program.read_bytes().lower()
        found = [contents]
        extra = [name for name in (b"vcruntime140", b"msvcp140", b"ucrtbase") if name in contents]
    if not found or extra:
        sys.exit(f"{program.name} needs more than the system has: {extra}")


def pack(target, version, programs, app):
    name = f"0101-{version}-{NAMES[target]}"
    folder = OUTPUT / name
    shutil.rmtree(folder, ignore_errors=True)
    folder.mkdir(parents=True)
    is_windows = "windows" in target
    for program in programs:
        check_libraries(target, program)
        shutil.copy2(program, folder)
    check_libraries(target, app)
    add_app(target, version, app, folder)
    readme = (ROOT / "scripts/README.txt").read_text(encoding="utf-8")
    readme = readme.replace("@VERSION@", version).replace("@RUN@", ".\\" if is_windows else "./")
    # Old text editors on Windows need its own line ends.
    newline = "\r\n" if is_windows else "\n"
    for file, text in [("README.txt", readme), ("LICENSES.txt", licenses(target) + "\n")]:
        with open(folder / file, "w", encoding="utf-8", newline=newline) as out:
            out.write(text)
    kind = "zip" if is_windows else "gztar"
    archive = shutil.make_archive(str(folder), kind, root_dir=OUTPUT, base_dir=name)
    shutil.rmtree(folder)
    return Path(archive)


def open_window(app, files):
    """Opens the window, where the system has a screen for it."""
    command = [app, "--folder", files, "--network", "local"]
    if platform.system() == "Linux" and not os.environ.get("DISPLAY"):
        if not shutil.which("xvfb-run"):
            print("There is no screen to open the window on")
            return
        command = ["xvfb-run", "-a", *command]
    # In a group of its own, because `xvfb-run` starts more programs.
    program = subprocess.Popen(command, start_new_session=True)
    try:
        end = time.monotonic() + 60
        # The window starts the node once it is there.
        while not (files / "local/control.json").exists():
            is_waiting = program.poll() is None and time.monotonic() < end
            assert is_waiting, "the window did not open"
            time.sleep(0.5)
        print("The window opened")
    finally:
        if platform.system() == "Windows":
            program.kill()
        else:
            # Nothing is left of the group if the window did not open.
            with contextlib.suppress(ProcessLookupError):
                os.killpg(program.pid, signal.SIGKILL)
        try:
            program.wait(60)
        except subprocess.TimeoutExpired:
            # No program can refuse this signal, so the system is stuck. This may be
            # why this check hung twice on GitHub's Intel Mac.
            print("The window was stopped, but the system does not end it")


def try_out(archive, version):
    """Unpacks the archive elsewhere, and creates a wallet and mines with it."""
    with tempfile.TemporaryDirectory() as place:
        place = Path(place)
        if archive.suffix == ".zip":
            with zipfile.ZipFile(archive) as file:
                file.extractall(place)
        else:
            with tarfile.open(archive) as file:
                file.extractall(place)
        [folder] = place.iterdir()
        names = {path.stem for path in folder.iterdir()}
        assert names == {APP, *PROGRAMS, "README", "LICENSES"}, names

        def run(program, *arguments, answers=""):
            result = subprocess.run(
                [folder / program, *arguments],
                input=answers.encode(),
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                timeout=300,
            )
            said = result.stdout.decode()
            assert result.returncode == 0, f"{program} {arguments}: {said}"
            return said

        for program in PROGRAMS:
            assert run(program, "--version").strip() == f"{program} {version}"
        app = f"{APP}.app/Contents/MacOS/{APP_PROGRAM}" if platform.system() == "Darwin" else APP
        assert run(app, "--version").strip() == f"{APP_PROGRAM} {version}"
        open_window(folder / app, place / "window")
        print(run("zero1-miner", "test"))

        files, wallet = str(place / "node"), str(place / "wallet")
        local = ["--network", "local"]
        create = ["create", *local, "--wallet", wallet, "--node", files]
        said = run("zero1-wallet", *create, answers="\n\n")
        address = re.search(r"first address: (\S+)", said).group(1)
        log = open(place / "log", "wb")
        running = []
        try:
            node = [folder / "zero1-node", *local, "--folder", files, "--listen", "none"]
            running.append(subprocess.Popen(node, stdout=log, stderr=log))
            miner = [folder / "zero1-miner", *local, "--light", "--alone", "--node", files]
            miner += ["--address", address, "--until-closed"]
            pipe = subprocess.PIPE
            running.append(subprocess.Popen(miner, stdin=pipe, stdout=log, stderr=log))
            end = time.monotonic() + 300
            while True:
                said = (place / "log").read_text(errors="replace")
                if said.count("Found block") >= 3:
                    break
                assert time.monotonic() < end, f"no blocks: {said}"
                assert all(program.poll() is None for program in running), said
                time.sleep(0.5)
            print(run("zero1-wallet", "balance", "--wallet", wallet, "--node", files))
            run("zero1-node", "stop", "--folder", files)
            # On Windows, a limited program that is killed ends only a moment later, and
            # until then its file can't be deleted.
            running[1].stdin.close()
            assert [program.wait(60) for program in running] == [0, 0]
        finally:
            for program in running:
                program.kill()
                program.wait()
            log.close()


def main():
    # If something hangs, this shows where.
    faulthandler.dump_traceback_later(30 * 60, exit=True)
    sys.stdout.reconfigure(line_buffering=True)
    if platform.system() == "Windows":
        sys.stdout.reconfigure(encoding="utf-8")
    target = re.search(r"^host: (\S+)$", output_of("rustc", "-vV"), re.MULTILINE).group(1)
    if target not in NAMES:
        sys.exit(f"there are no packages for {target}")
    manifest = (ROOT / "Cargo.toml").read_text(encoding="utf-8")
    version = re.search(r'^version = "(.+)"$', manifest, re.MULTILINE).group(1)
    archive = pack(target, version, *build(target))
    try_out(archive, version)
    digest = hashlib.sha256(archive.read_bytes()).hexdigest()
    print(f"{digest}  {archive.name}  {archive.stat().st_size / 1e6:.1f} MB")


if __name__ == "__main__":
    main()
