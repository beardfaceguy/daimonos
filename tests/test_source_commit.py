"""`--version` names the commit a binary was built from (vikunja #1764).

`option_env!` alone decays to `unknown` when no build sets the variable, and no
build did. Each test here compiles a tiny package with the real `build.rs`, so
the git rules are checked without building daimonos. The last tests check that
the release workflow supplies the commit and refuses a binary without it.
"""
import os
import pathlib
import re
import shutil
import subprocess

import pytest

REPO = pathlib.Path(__file__).resolve().parent.parent
WORKFLOW = REPO / ".github" / "workflows" / "release.yml"
SUPPLIED = "0123456789abcdef0123456789abcdef01234567"


def environment(**extra):
    """The test's environment, without git or commit settings from outside."""
    kept = {k: v for k, v in os.environ.items()
            if not k.startswith("GIT_") and k not in ("DAIMONOS_SOURCE_COMMIT", "CARGO_TARGET_DIR")}
    identity = {f"GIT_{who}_{what}": value for who in ("AUTHOR", "COMMITTER")
                for what, value in (("NAME", "test"), ("EMAIL", "test@example.invalid"))}
    return {**kept, "GIT_CONFIG_GLOBAL": os.devnull, "GIT_CONFIG_NOSYSTEM": "1", **identity, **extra}


def git(cwd, *args):
    return subprocess.run(["git", *args], cwd=cwd, env=environment(), check=True,
                          capture_output=True, text=True, timeout=30).stdout.strip()


class Package:
    """A package with the repository's build script that prints its commit."""

    def __init__(self, root):
        self.root = root
        (root / "src").mkdir(parents=True)
        shutil.copy(REPO / "rust-toolchain.toml", root)
        if (REPO / "build.rs").exists():
            shutil.copy(REPO / "build.rs", root)
        (root / "Cargo.toml").write_text('[package]\nname = "probe"\nversion = "0.0.0"\nedition = "2021"\n[workspace]\n')
        (root / "src" / "main.rs").write_text(
            'fn main() { println!("{}", option_env!("DAIMONOS_SOURCE_COMMIT").unwrap_or("unknown")); }\n')
        (root / ".gitignore").write_text("target\n")
        (root / "NOTES.md").write_text("one\n")

    def build(self, **env):
        return subprocess.run(["cargo", "build", "--offline"], cwd=self.root, env=environment(**env),
                              capture_output=True, text=True, timeout=120)

    def reported(self, **env):
        done = self.build(**env)
        assert done.returncode == 0, done.stderr
        return subprocess.run([self.root / "target" / "debug" / "probe"], check=True,
                              capture_output=True, text=True, timeout=10).stdout.strip()

    def commit(self, message="change"):
        git(self.root, "add", "-A")
        git(self.root, "commit", "-q", "--allow-empty", "-m", message)
        return git(self.root, "rev-parse", "HEAD")


@pytest.fixture
def package(tmp_path):
    return Package(tmp_path / "package")


@pytest.fixture
def repository(package):
    git(package.root, "init", "-q", "-b", "main")
    package.reported()  # Creates Cargo.lock, so the first commit holds it.
    package.commit("first")
    return package


def test_a_clean_tree_reports_its_commit_and_follows_new_commits(repository):
    assert repository.reported() == git(repository.root, "rev-parse", "HEAD")

    # The sources stay the same, so only HEAD tells cargo that the value is old.
    second = repository.commit("second")
    assert repository.reported() == second

    git(repository.root, "pack-refs", "--all")
    third = repository.commit("third")
    assert repository.reported() == third

    git(repository.root, "checkout", "-q", "--detach", second)
    assert repository.reported() == second


def test_an_uncommitted_change_to_a_build_input_is_marked_dirty(repository):
    head = git(repository.root, "rev-parse", "HEAD")
    main = repository.root / "src" / "main.rs"
    original = main.read_text()

    main.write_text(original + "// changed\n")
    assert repository.reported() == f"{head}-dirty"
    main.write_text(original)
    assert repository.reported() == head

    extra = repository.root / "src" / "extra.rs"
    extra.write_text("// not tracked\n")
    assert repository.reported() == f"{head}-dirty"


def test_a_change_outside_the_build_inputs_is_not_dirty_and_rebuilds_nothing(repository):
    head = repository.reported()
    (repository.root / "NOTES.md").write_text("two\n")
    done = repository.build()
    assert "Compiling" not in done.stderr, done.stderr
    assert repository.reported() == head


def test_a_linked_worktree_reports_its_own_commit(repository, tmp_path):
    first = git(repository.root, "rev-parse", "HEAD")
    linked = tmp_path / "linked"
    git(repository.root, "worktree", "add", "-q", "--detach", str(linked))
    newer = repository.commit("only on main")
    copy = Package.__new__(Package)
    copy.root = linked
    assert copy.reported() == first != newer


def test_no_git_metadata_reports_unknown(package):
    assert package.reported() == "unknown"


def test_another_repository_around_the_sources_is_not_reported(package):
    """A source archive unpacked inside a repository is not that repository's commit."""
    outer = package.root.parent
    git(outer, "init", "-q", "-b", "main")
    git(outer, "commit", "-q", "--allow-empty", "-m", "outer")
    assert package.reported() == "unknown"


def test_git_variables_from_a_hook_do_not_change_the_answer(repository, tmp_path):
    other = tmp_path / "other"
    other.mkdir()
    git(other, "init", "-q", "-b", "main")
    git(other, "commit", "-q", "--allow-empty", "-m", "other")
    head = git(repository.root, "rev-parse", "HEAD")
    (repository.root / "src" / "main.rs").touch()
    assert repository.reported(GIT_DIR=str(other / ".git"), GIT_WORK_TREE=str(repository.root)) == head


def test_a_supplied_commit_wins_and_an_empty_one_counts_as_absent(repository):
    head = git(repository.root, "rev-parse", "HEAD")
    assert repository.reported(DAIMONOS_SOURCE_COMMIT=SUPPLIED) == SUPPLIED
    assert repository.reported(DAIMONOS_SOURCE_COMMIT="") == head


@pytest.mark.parametrize("value", ["unknown", "main", SUPPLIED[:12], SUPPLIED.upper()])
def test_a_supplied_value_that_is_not_a_full_commit_id_fails_the_build(package, value):
    done = package.build(DAIMONOS_SOURCE_COMMIT=value)
    assert done.returncode != 0
    assert "DAIMONOS_SOURCE_COMMIT" in done.stderr


def test_the_build_inputs_cover_what_the_container_build_needs():
    """The Dockerfile copies only what the binary is built from. A file that is
    missing from the list could change the binary without `-dirty`."""
    listed = re.search(r"const INPUTS: .*?= \[(.*?)\];", (REPO / "build.rs").read_text(), re.S)
    inputs = set(re.findall(r'"([^"]+)"', listed.group(1)))
    build_stage = (REPO / "Dockerfile").read_text().split("# ---- runtime stage ----")[0]
    copied = {source.removeprefix("./") for line in re.findall(r"^COPY (.+)$", build_stage, re.M)
              for source in line.split()[:-1]}
    assert copied and copied <= inputs, sorted(copied - inputs)


def step(name):
    """The text of one step of the release workflow."""
    match = re.search(rf"^      - name: {re.escape(name)}\n(.*?)(?=^      - |^  \w)", WORKFLOW.read_text(), re.M | re.S)
    assert match, f"no step named {name!r}"
    return match.group(1)


def test_the_release_build_supplies_the_commit_and_refuses_a_binary_without_it():
    build = step("Build release binary")
    assert re.search(r"^ +DAIMONOS_SOURCE_COMMIT: \$\{\{ github\.sha \}\}$", build, re.M)
    assert re.search(r'grep -q\w*F\w* "\$DAIMONOS_SOURCE_COMMIT" "?target/', build)
    assert build.index("cargo build") < build.index("grep -q")


def test_the_release_test_job_checks_the_reported_commit():
    verify = step("Extract and verify binary")
    assert '| grep -Fx "source_commit $GITHUB_SHA"' in verify
