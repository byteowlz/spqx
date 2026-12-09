"""Corresponding source for reviewed public Cargo Git dependencies."""
import re
import subprocess
import tarfile
from pathlib import Path, PurePosixPath

VOQX = re.compile(r"git\+https://github\.com/byteowlz/voqx\.git\?rev=([0-9a-f]{40})#\1")
VOQX_PATHS = ("Cargo.toml", "Cargo.lock", "LICENSE", "README.md", "clippy.toml", "crates")


def stage_voqx(stage, package, copy_file, digest):
    """Record the exact public voqx-core source, its workspace, and MIT license."""
    match = VOQX.fullmatch(package["source"])
    if package["name"] != "voqx-core" or not match:
        raise ValueError("unreviewed public Cargo Git source: " + package["name"])
    if not re.fullmatch(r"[0-9A-Za-z.+-]+", package["version"]):
        raise ValueError("invalid voqx-core version")
    revision = match[1]
    crate = Path(package["manifest_path"]).resolve()
    root = Path(subprocess.check_output(["git", "rev-parse", "--show-toplevel"], cwd=crate.parent, text=True).strip()).resolve()
    if crate != root / "crates/voqx-core/Cargo.toml":
        raise ValueError("unexpected voqx-core source layout")
    head = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=root, text=True).strip()
    if head != revision:
        raise ValueError("voqx-core checkout does not match the Cargo pin")
    subprocess.run(["git", "diff", "--quiet", "HEAD", "--", *VOQX_PATHS], cwd=root, check=True)
    identity = f'voqx-core-{package["version"]}-{revision[:12]}'
    relative = f"sources/rust/{identity}.tar.gz"
    archive = stage / relative
    archive.parent.mkdir(parents=True, exist_ok=True)
    with archive.open("xb") as output:
        subprocess.run(["git", "archive", "--format=tar.gz", f"--prefix={identity}/", revision, *VOQX_PATHS],
                       cwd=root, stdout=output, check=True)
    with tarfile.open(archive, "r:gz") as source:
        if source.pax_headers.get("comment") != revision:
            raise ValueError("voqx-core archive lacks the pinned revision")
        for entry in source:
            path = PurePosixPath(entry.name)
            if (not (entry.isfile() or entry.isdir()) or path.is_absolute()
                or set(path.parts) & {"..", ".git", ".trx", ".pi"}
                or path.suffix.lower() in {".wav", ".mp3", ".flac", ".onnx", ".safetensors", ".gguf"}):
                raise ValueError("unexpected content in voqx-core source: " + entry.name)
    copy_file(root / "LICENSE", stage / "licenses" / "rust" / identity / "LICENSE")
    return {"name": package["name"], "version": package["version"], "license": package["license"],
            "source": package["source"], "revision": revision, "source_archive": relative,
            "source_sha256": digest(archive), "notices": ["LICENSE"]}
