"""Model-free bundle integrity/escape regressions; run with uv/unittest."""
import hashlib
import json
import os
import subprocess
import struct
import zipfile
from pathlib import Path
import tempfile
import unittest
import package

class Integrity(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.root = Path(self.temp.name)
        (self.root/'file').write_bytes(b'public synthetic fixture')
        self.record = {'file': {'sha256': hashlib.sha256(b'public synthetic fixture').hexdigest()}}
        self.save()
    def tearDown(self):
        self.temp.cleanup()
    def save(self):
        (self.root/'manifest.json').write_text(json.dumps({'files':self.record}))
    def test_good(self):
        self.assertEqual(package.verify(self.root),1)
    def test_changed(self):
        (self.root/'file').write_bytes(b'changed')
        with self.assertRaises(ValueError): package.verify(self.root)
    def test_missing(self):
        (self.root/'file').unlink()
        with self.assertRaises(ValueError): package.verify(self.root)
    def test_parent_path(self):
        self.record['../outside']={'sha256':'bad'};self.save()
        with self.assertRaises(ValueError): package.verify(self.root)
    def test_absolute_path(self):
        self.record[str(self.root/'absolute')]={'sha256':'bad'};self.save()
        with self.assertRaises(ValueError): package.verify(self.root)
    def test_escaping_link(self):
        (self.root/'link').symlink_to(self.root.parent)
        self.record['link']={'symlink':str(self.root.parent)};self.save()
        with self.assertRaises(ValueError): package.verify(self.root)

    def test_binary_architecture(self):
        path=self.root/'binary';data=bytearray(128);data[:6]=b'\x7fELF\x02\x01';struct.pack_into('<H',data,18,62);path.write_bytes(data)
        package.check_binary(path,'x86_64-unknown-linux-gnu')
        with self.assertRaises(ValueError): package.check_binary(path,'aarch64-apple-darwin')
        data=bytearray(128);struct.pack_into('<II',data,0,0xfeedfacf,0x100000c);path.write_bytes(data)
        package.check_binary(path,'aarch64-apple-darwin')
        data=bytearray(128);data[:2]=b'MZ';struct.pack_into('<I',data,60,80);data[80:84]=b'PE\0\0';struct.pack_into('<H',data,84,0x8664);path.write_bytes(data)
        package.check_binary(path,'x86_64-pc-windows-msvc')
    def test_extra_file(self):
        (self.root/'unexpected.dll').write_bytes(b'not recorded')
        with self.assertRaises(ValueError): package.verify(self.root)
    def test_corresponding_source_archive_works_without_private_agent_docs(self):
        import tarfile
        from types import SimpleNamespace
        from unittest.mock import patch

        repo = self.root / "checkout"
        repo.mkdir()
        paths = ("Cargo.toml", "Cargo.lock", "crates/demo.rs", "scripts/demo.sh",
                 "docs/guide.md", "LICENSE", "README.md", "CHANGELOG.md", "justfile", "install.sh")
        for name in paths:
            path = repo / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text("synthetic fixture\n")
        git = ["git", "-C", str(repo), "-c", "user.name=fixture", "-c", "user.email=fixture@example.invalid"]
        subprocess.run(git + ["init", "-q"], check=True)
        subprocess.run(git + ["add", "--", *paths], check=True)
        subprocess.run(git + ["commit", "-qm", "fixture"], check=True)
        stage = self.root / "stage"
        (stage / "sources").mkdir(parents=True)
        with patch.object(package, "ROOT", repo):
            package.add_corresponding_sources(stage, SimpleNamespace(native_source=None, project_source=None))
        with tarfile.open(stage / "sources/spqx.tar.gz") as archive:
            self.assertEqual({entry.name for entry in archive if entry.isfile()}, set(paths))

    def test_pinned_public_git_dependency_has_archive_and_license(self):
        import tarfile
        from public_rust_source import stage_voqx

        repo = self.root / "voqx"
        repo.mkdir()
        crate = repo / "crates/voqx-core/Cargo.toml"
        crate.parent.mkdir(parents=True)
        for name in ("Cargo.toml", "Cargo.lock", "LICENSE", "README.md", "clippy.toml",
                     "crates/voqx-core/Cargo.toml", "AGENTS.md"):
            (repo / name).write_text("synthetic fixture\n")
        git = ["git", "-C", str(repo), "-c", "user.name=fixture", "-c", "user.email=fixture@example.invalid"]
        subprocess.run(git + ["init", "-q"], check=True)
        subprocess.run(git + ["add", "."], check=True)
        subprocess.run(git + ["commit", "-qm", "fixture"], check=True)
        pin = subprocess.check_output(git + ["rev-parse", "HEAD"], text=True).strip()
        meta = {"name": "voqx-core", "version": "0.1.0", "license": "MIT", "manifest_path": str(crate),
                "source": f"git+https://github.com/byteowlz/voqx.git?rev={pin}#{pin}"}
        stage = self.root / "materials"
        receipt = stage_voqx(stage, meta, package.copy_file, package.digest)
        self.assertEqual(receipt["revision"], pin)
        self.assertEqual(receipt["notices"], ["LICENSE"])
        archive_path = stage / receipt["source_archive"]
        self.assertEqual(package.digest(archive_path), receipt["source_sha256"])
        with tarfile.open(archive_path) as archive:
            members = [entry.name for entry in archive if entry.isfile()]
            self.assertTrue(any(name.endswith("/crates/voqx-core/Cargo.toml") for name in members))
            self.assertFalse(any(name.endswith("/AGENTS.md") for name in members))
        with self.assertRaisesRegex(ValueError, "unreviewed"):
            stage_voqx(stage, dict(meta, source=meta["source"].replace("github.com", "example.invalid")),
                       package.copy_file, package.digest)
        with self.assertRaisesRegex(ValueError, "does not match"):
            stage_voqx(stage, dict(meta, source=meta["source"].replace(pin, "0" * 40)),
                       package.copy_file, package.digest)

    def test_windows_bundle_uses_the_system_crt(self):
        builder = (Path(__file__).parent / "build-bundle.cmd").read_text()
        self.assertIn("Visual C++ v14 Redistributable (x64)", builder)
        self.assertNotIn("VCToolsRedistDir", builder)
        self.assertNotIn("--extra-library", builder)

    def test_mlx_corresponding_sources_are_taken_from_the_selected_out_dir(self):
        import tarfile
        from native_materials import collect

        build = self.root / "build"
        chosen = build / "chosen/out"
        for root, text in [(build / "other/out", "wrong"), (chosen, "compiled")]:
            source = root / "build/_deps/mlx-src"
            source.mkdir(parents=True)
            (source / "source.cpp").write_text(text)
        bundled = self.root / "materials"
        records = collect(chosen, bundled)
        self.assertEqual([r["component"] for r in records], ["mlx-src"])
        with tarfile.open(bundled / records[0]["source_archive"]) as archive:
            self.assertEqual(archive.extractfile("mlx-src/source.cpp").read(), b"compiled")

    def test_old_zip_timestamp(self):
        os.utime(self.root/'file',(0,0))
        archive=package.write_archive(self.root,True)
        try:
            with zipfile.ZipFile(archive) as z:
                self.assertEqual(z.read(self.root.name+'/file'),b'public synthetic fixture')
                self.assertGreaterEqual(z.getinfo(self.root.name+'/file').date_time[0],1980)
        finally: archive.unlink()
    @unittest.skipIf(os.name=='nt','Linux launcher uses GNU readlink')
    def test_installed_symlink_launcher(self):
        if subprocess.run(['readlink','-f','/'],capture_output=True).returncode != 0:
            self.skipTest('GNU readlink unavailable')
        stage=self.root/'stage';(stage/'bin').mkdir(parents=True)
        for name in ('spqx','spqx-tts-worker'):
            path=stage/'bin'/name;path.write_text('#!/usr/bin/env bash\nprintf synthetic-ok');path.chmod(0o755)
            package.unix_launcher(stage,name)
        package.installers(stage,'synthetic',False)
        prefix=self.root/'prefix with spaces'
        subprocess.run(['bash',str(stage/'install.sh'),str(prefix)],check=True,capture_output=True)
        result=subprocess.run([str(prefix/'bin/spqx')],check=True,capture_output=True,text=True)
        self.assertEqual(result.stdout,'synthetic-ok')
        again=subprocess.run(['bash',str(stage/'install.sh'),str(prefix)],capture_output=True)
        self.assertNotEqual(again.returncode,0)

if __name__=='__main__': unittest.main()
