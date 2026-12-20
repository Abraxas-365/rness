#!/usr/bin/env python3
"""Offline installer acceptance; never writes to the real home directory."""
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

REPO = Path(__file__).resolve().parents[1]


class InstallerTests(unittest.TestCase):
    def test_lockfile_is_committed_for_locked_builds(self):
        # install.sh builds with --locked; GitHub archives and clones only
        # contain tracked files, so an untracked Cargo.lock breaks every install.
        self.assertIn("--locked", (REPO / "install.sh").read_text())
        result = subprocess.run(["git", "-C", str(REPO), "ls-files", "--error-unmatch", "Cargo.lock"],
                                capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, "Cargo.lock must be tracked by git")
        ignored = subprocess.run(["git", "-C", str(REPO), "check-ignore", "-q", "--no-index", "Cargo.lock"])
        self.assertNotEqual(ignored.returncode, 0, "Cargo.lock must not be gitignored")

    def test_experimental_prebuilt_requires_matching_opt_in(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            binary = root / "binary"
            binary.write_text("#!/bin/sh\nprintf '%s\\n' '--control-socket'\n")
            binary.chmod(0o755)
            env = dict(os.environ, HOME=str(root))
            command = ["bash", str(REPO / "install.sh"), "--binary", str(binary)]
            self.assertNotEqual(subprocess.run(command, env=env, capture_output=True).returncode, 0)
            self.assertFalse((root / ".local/bin/rness").exists())
            result = subprocess.run(command + ["--experimental-control"], env=env, capture_output=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            binary.write_text("#!/bin/sh\nexit 42\n")
            self.assertNotEqual(subprocess.run(command + ["--replace-binary"], env=env, capture_output=True).returncode, 0)
            binary.write_text("#!/bin/sh\nexit 0\n")
            self.assertNotEqual(subprocess.run(command + ["--replace-binary", "--experimental-control"], env=env, capture_output=True).returncode, 0)

    def test_install_upgrade_and_preserve_user_configuration(self):
        with tempfile.TemporaryDirectory(prefix="rness install ") as temporary:
            root = Path(temporary)
            home = root / "home"
            home.mkdir()
            binary = root / "test binary"
            binary.write_text("#!/bin/sh\nexit 0\n")
            binary.chmod(0o755)
            env = dict(os.environ, HOME=str(home))
            command = ["bash", str(REPO / "install.sh"), "--binary", str(binary)]

            def run(*args):
                return subprocess.run(command + list(args), env=env, cwd=root,
                                      capture_output=True, text=True)

            result = run()
            self.assertEqual(result.returncode, 0, result.stderr)
            installed = home / ".local/bin/rness"
            self.assertEqual(installed.read_bytes(), binary.read_bytes())
            config = home / ".rness"
            for source in (REPO / "flavors/default").rglob("*"):
                if source.is_file():
                    self.assertEqual(source.read_bytes(), (config / source.relative_to(REPO / "flavors/default")).read_bytes())
            (config / "init.lua").write_text("-- user configuration\n")
            (config / "private.txt").write_text("keep me")
            snapshot = {str(p.relative_to(config)): p.read_bytes() for p in config.rglob("*") if p.is_file()}
            binary.write_text('#!/bin/sh\nif [ "$1" = "--help" ]; then exit 0; fi\nexit 42\n')
            self.assertNotEqual(run().returncode, 0)
            self.assertNotEqual(installed.read_bytes(), binary.read_bytes())
            result = run("--replace-binary")
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(installed.read_bytes(), binary.read_bytes())
            self.assertEqual(snapshot, {str(p.relative_to(config)): p.read_bytes() for p in config.rglob("*") if p.is_file()})
            self.assertFalse(list(installed.parent.glob(".rness-install.*")))

    def test_bootstrap_installs_from_source_archive_and_forwards_options(self):
        with tempfile.TemporaryDirectory(prefix="rness bootstrap ") as temporary:
            root = Path(temporary)
            home = root / "home"
            home.mkdir()
            archive_root = root / "archive" / "rness-main"
            archive_root.mkdir(parents=True)
            subprocess.run(["cp", str(REPO / "install.sh"), str(archive_root / "install.sh")], check=True)
            subprocess.run(["cp", "-R", str(REPO / "flavors"), str(archive_root / "flavors")], check=True)
            fake_bin = root / "bin"
            fake_bin.mkdir()
            (fake_bin / "curl").write_text(
                "#!/bin/sh\n"
                "if [ \"$1\" = \"--proto\" ]; then shift 4; fi\n"
                "if [ \"$1\" = \"https://sh.rustup.rs\" ]; then exit 1; fi\n"
                "while [ \"$1\" != \"-o\" ]; do shift; done\n"
                "cp \"$RNESS_TEST_ARCHIVE\" \"$2\"\n"
            )
            (fake_bin / "curl").chmod(0o755)
            tarball = root / "rness.tar.gz"
            subprocess.run(["tar", "-czf", str(tarball), "-C", str(archive_root.parent), archive_root.name], check=True)
            binary = root / "rness-test"
            binary.write_text("#!/bin/sh\nexit 0\n")
            binary.chmod(0o755)
            env = dict(os.environ, HOME=str(home), PATH=f"{fake_bin}:{os.environ['PATH']}", RNESS_TEST_ARCHIVE=str(tarball))
            result = subprocess.run(
                ["sh", str(REPO / "bootstrap.sh"), "--binary", str(binary)],
                env=env, cwd=root, capture_output=True, text=True,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual((home / ".local/bin/rness").read_bytes(), binary.read_bytes())
            self.assertTrue((home / ".rness/init.lua").is_file())

        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            binary = root / "binary"
            binary.write_text("#!/bin/sh\nexit 0\n")
            binary.chmod(0o755)
            config_target = root / "existing"
            config_target.mkdir()
            (root / ".rness").symlink_to(config_target, target_is_directory=True)
            env = dict(os.environ, HOME=str(root))
            command = ["bash", str(REPO / "install.sh"), "--binary", str(binary)]
            result = subprocess.run(command, env=env, capture_output=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(list(config_target.iterdir()), [])
            installed = root / ".local/bin/rness"
            installed.unlink()
            installed.symlink_to(binary)
            self.assertNotEqual(subprocess.run(command + ["--replace-binary"], env=env, capture_output=True).returncode, 0)
            self.assertEqual(binary.read_text(), "#!/bin/sh\nexit 0\n")
            for args in [["--unknown"], ["--bin-dir"], ["--binary", "missing"]]:
                result = subprocess.run(["bash", str(REPO / "install.sh")] + args, env=env, capture_output=True)
                self.assertNotEqual(result.returncode, 0)


if __name__ == "__main__":
    unittest.main()
