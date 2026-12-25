"""`scripts/install-native.sh`: build for this machine, install, re-pin Konzern.

`cargo`, `uv` and `sudo` are stand-ins that record how they were called, so the
tests build nothing and touch nothing outside their temporary directory.
"""
import os
import pathlib
import shutil
import subprocess

import pytest

SCRIPT = pathlib.Path(__file__).resolve().parent.parent / "scripts" / "install-native.sh"

CARGO = """#!/usr/bin/env bash
echo "cargo $* | $RUSTFLAGS | $CARGO_PROFILE_RELEASE_LTO | $CARGO_PROFILE_RELEASE_CODEGEN_UNITS" >> "$CALLS"
echo "${DAIMONOS_SOURCE_COMMIT-unset} ${CARGO_BUILD_TARGET-unset}" > "$CALLS.env"
[ -z "${CARGO_FAILS:-}" ] || exit 101
[ -z "${CARGO_BUILDS_ELSEWHERE:-}" ] || exit 0
mkdir -p target/native/release
printf '#!/bin/sh\\necho daimonos new\\n' > target/native/release/daimonos
chmod +x target/native/release/daimonos
"""
UV = """#!/usr/bin/env bash
echo "uv $* | in $PWD | $(cat "$HARNESS" 2>/dev/null | tail -1)" >> "$CALLS"
exit "${UV_EXIT:-0}"
"""
SUDO = """#!/usr/bin/env bash
echo "sudo $*" >> "$CALLS"
exit "${SUDO_EXIT:-0}"
"""


class Setup:
    def __init__(self, tmp):
        self.repo = tmp / "daimonos"
        self.konzern = tmp / "konzern"
        self.dest = tmp / "bin" / "daimonos"
        self.harness = self.konzern / "local" / "bin" / "daimonos"
        self.calls_file = tmp / "calls"
        tools = tmp / "tools"
        for folder in (self.repo / "scripts", self.dest.parent, tools):
            folder.mkdir(parents=True)
        shutil.copy(SCRIPT, self.repo / "scripts")
        for name, text in (("cargo", CARGO), ("uv", UV), ("sudo", SUDO)):
            (tools / name).write_text(text)
            (tools / name).chmod(0o755)
        self.dest.write_text("old installed\n")
        subprocess.run(["git", "init", "-q", str(self.repo)], check=True)
        self.env = {k: v for k, v in os.environ.items()
                    if not k.startswith(("GIT_", "CARGO", "KONZERN", "DAIMONOS")) and k != "RUSTFLAGS"}
        self.env.update(PATH=f"{tools}:{os.environ['PATH']}", CALLS=str(self.calls_file),
                        HARNESS=str(self.harness), DAIMONOS_INSTALL_PATH=str(self.dest))

    def add_konzern(self, binary="local/bin/daimonos"):
        self.harness.parent.mkdir(parents=True)
        self.harness.write_text("old harness\n")
        (self.konzern / "konzern.toml").write_text(f'[harness]\nbinary = "{binary}"\nsha256 = "00"\n')

    def git(self, *args):
        return subprocess.run(["git", "-C", str(self.repo), "-c", "user.name=t", "-c", "user.email=t@example.com",
                               "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null", *args],
                              env=self.env, check=True, capture_output=True, text=True).stdout.strip()

    def commit(self):
        self.git("add", "-A")
        self.git("commit", "-q", "-m", "x")
        return self.git("rev-parse", "HEAD")

    def run(self, *args, cwd="/", **env):
        return subprocess.run(["bash", str(self.repo / "scripts" / SCRIPT.name), *args],
                              env={**self.env, **env}, cwd=cwd, capture_output=True, text=True, timeout=30)

    @property
    def calls(self):
        return self.calls_file.read_text().splitlines() if self.calls_file.exists() else []

    @property
    def build_env(self):
        """The DAIMONOS_SOURCE_COMMIT and CARGO_BUILD_TARGET that cargo saw."""
        return self.calls_file.with_name("calls.env").read_text().split()


@pytest.fixture
def setup(tmp_path):
    return Setup(tmp_path)


def test_builds_with_the_three_options_and_installs(setup):
    done = setup.run()
    assert done.returncode == 0, done.stderr
    assert setup.calls == [
        "cargo build --release --locked --target-dir target/native | -C target-cpu=native | fat | 1"]
    assert "daimonos new" in setup.dest.read_text()
    assert os.access(setup.dest, os.X_OK)
    assert "no konzern.toml" in done.stdout.lower()


def test_keeps_the_callers_own_rustflags(setup):
    assert setup.run(RUSTFLAGS="--cfg mine").returncode == 0
    assert "| --cfg mine -C target-cpu=native |" in setup.calls[0]


@pytest.mark.parametrize("absolute", [False, True])
def test_replaces_konzerns_own_copy_before_pinning_it(setup, absolute):
    setup.add_konzern(str(setup.harness) if absolute else "local/bin/daimonos")
    done = setup.run()
    assert done.returncode == 0, done.stderr
    settings = setup.konzern / "konzern.toml"
    # The stand-in uv reports what the harness held when it was asked to pin it.
    assert setup.calls[1:] == [
        f"uv run --frozen konzern --settings {settings} harness pin | in {setup.konzern} | echo daimonos new"]
    assert (setup.harness.parent / "daimonos.previous").read_text() == "old harness\n"


def test_a_konzern_that_uses_the_installed_binary_is_only_pinned(setup):
    setup.add_konzern(str(setup.dest))
    assert setup.run().returncode == 0
    assert len(setup.calls) == 2 and "harness pin" in setup.calls[1]
    assert setup.harness.read_text() == "old harness\n"
    # Installed once, so the previous copy is still the one from before.
    assert (setup.dest.parent / "daimonos.previous").read_text() == "old installed\n"


def test_konzern_dir_overrides_the_default_location(setup, tmp_path):
    setup.add_konzern()
    moved = tmp_path / "elsewhere"
    setup.konzern.rename(moved)
    done = setup.run(KONZERN_DIR=str(moved))
    assert done.returncode == 0, done.stderr
    assert "daimonos new" in (moved / "local" / "bin" / "daimonos").read_text()


def test_a_named_konzern_without_settings_fails_before_the_build(setup, tmp_path):
    done = setup.run(KONZERN_DIR=str(tmp_path / "missing"))
    assert done.returncode != 0 and "konzern.toml" in done.stderr
    assert setup.calls == []


def test_konzern_settings_without_a_harness_fail_before_the_build(setup):
    setup.add_konzern()
    (setup.konzern / "konzern.toml").write_text("[storage]\n")
    done = setup.run()
    assert done.returncode != 0 and "[harness]" in done.stderr
    assert setup.calls == []


def test_a_failed_build_changes_nothing(setup):
    setup.add_konzern()
    assert setup.run(CARGO_FAILS="1").returncode != 0
    assert setup.dest.read_text() == "old installed\n"
    assert setup.harness.read_text() == "old harness\n"
    assert len(setup.calls) == 1


@pytest.mark.skipif(os.geteuid() == 0, reason="root can write anywhere")
def test_a_refused_sudo_leaves_konzern_alone(setup):
    setup.add_konzern()
    setup.dest.parent.chmod(0o555)
    try:
        done = setup.run(SUDO_EXIT="1")
    finally:
        setup.dest.parent.chmod(0o755)
    assert done.returncode != 0
    assert setup.calls[1].startswith("sudo ")
    assert setup.dest.read_text() == "old installed\n"
    assert setup.harness.read_text() == "old harness\n"


def test_a_failed_pin_keeps_its_exit_code_and_says_what_to_do(setup):
    setup.add_konzern()
    done = setup.run(UV_EXIT="2")
    assert done.returncode == 2
    assert "refuse to run" in done.stderr
    assert "konzern harness pin" in done.stderr and str(setup.konzern) in done.stderr


def test_the_build_is_told_its_commit(setup):
    head = setup.commit()
    # A value left over from the caller's shell must not win.
    assert setup.run(DAIMONOS_SOURCE_COMMIT="0" * 40).returncode == 0
    assert setup.build_env[0] == head

    (setup.repo / "untracked").write_text("x")
    assert setup.run().returncode == 0
    assert setup.build_env[0] == head

    with (setup.repo / "scripts" / SCRIPT.name).open("a") as script:
        script.write("\n# changed\n")
    assert setup.run().returncode == 0
    assert setup.build_env[0] == f"{head}-dirty"


def test_a_build_script_finds_the_commit_itself(setup):
    """The build.rs of #1764 asks git, and refuses a supplied `-dirty` commit."""
    (setup.repo / "build.rs").write_text("fn main() {}\n")
    setup.commit()
    assert setup.run(DAIMONOS_SOURCE_COMMIT="0" * 40).returncode == 0
    assert setup.build_env[0] == "unset"


def test_a_repeated_install_keeps_the_rollback_copies(setup):
    setup.add_konzern()
    assert setup.run().returncode == 0
    assert setup.run().returncode == 0
    assert (setup.dest.parent / "daimonos.previous").read_text() == "old installed\n"
    assert (setup.harness.parent / "daimonos.previous").read_text() == "old harness\n"


def test_relative_paths_start_from_the_callers_folder(setup, tmp_path):
    setup.add_konzern()
    moved = tmp_path / "caller" / "factory"
    moved.parent.mkdir()
    setup.konzern.rename(moved)
    done = setup.run(cwd=tmp_path / "caller", KONZERN_DIR="factory", DAIMONOS_INSTALL_PATH="../bin/daimonos")
    assert done.returncode == 0, done.stderr
    assert "daimonos new" in setup.dest.read_text()
    assert "daimonos new" in (moved / "local" / "bin" / "daimonos").read_text()


def test_an_install_path_that_is_a_link_is_replaced_not_followed(setup, tmp_path):
    target = tmp_path / "target"
    target.write_text("elsewhere\n")
    setup.dest.unlink()
    setup.dest.symlink_to(target)
    assert setup.run().returncode == 0
    assert target.read_text() == "elsewhere\n"
    assert not setup.dest.is_symlink() and "daimonos new" in setup.dest.read_text()


def test_the_callers_build_target_is_ignored(setup):
    assert setup.run(CARGO_BUILD_TARGET="x86_64-unknown-linux-musl").returncode == 0
    assert setup.build_env[1] == "unset"


def test_an_older_build_is_never_installed(setup):
    """A cargo setting can still send the binary to another folder."""
    assert setup.run().returncode == 0
    setup.dest.write_text("old installed\n")
    assert setup.run(CARGO_BUILDS_ELSEWHERE="1").returncode != 0
    assert setup.dest.read_text() == "old installed\n"
