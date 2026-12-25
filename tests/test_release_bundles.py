"""The release workflow, server.json, and the docs name the same binaries.

`release.yml` builds one archive and one MCPB bundle for each matrix entry. Its
registry step then fills in `server.json` by position. A platform that is
missing from one of these places gives a wrong checksum, a registry entry for a
file that does not exist, or a download link that returns 404 (vikunja #1818).
"""
import json
import pathlib
import re

REPO = pathlib.Path(__file__).resolve().parent.parent
WORKFLOW = (REPO / ".github" / "workflows" / "release.yml").read_text()
DOCS = ["README.md", "INSTALL.md", "docs/install.md"]


def built_artifacts():
    names = re.findall(r"^ +artifact: (daimonos-\S+)$", WORKFLOW, re.M)
    assert names, "no artifacts found in the build matrix"
    return names


def test_registry_step_and_server_json_name_the_built_bundles():
    packages = json.loads((REPO / "server.json").read_text())["packages"]
    published = [package["identifier"].rsplit("/", 1)[1] for package in packages]
    assert sorted(published) == sorted(f"{name}.mcpb" for name in built_artifacts())

    # The step writes each checksum to packages[index].
    indexes = {name: int(index) for name, index in re.findall(r"'(daimonos-\S+\.mcpb)': (\d+)", WORKFLOW)}
    assert indexes == {name: index for index, name in enumerate(published)}


def test_latest_download_links_name_built_archives():
    built = {f"{name}.tar.gz" for name in built_artifacts()}
    for doc in DOCS:
        linked = set(re.findall(r"releases/latest/download/(\S+)", (REPO / doc).read_text()))
        assert linked, f"{doc}: no download links found"
        assert linked <= built, f"{doc}: links to files that no release builds: {sorted(linked - built)}"
