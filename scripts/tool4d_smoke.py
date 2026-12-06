"""Exercise the CLI against an isolated reference fixture and real tool4d."""
import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path


def run(command, environment, timeout=300):
    result = subprocess.run(command, env=environment, capture_output=True, text=True, timeout=timeout)
    if result.returncode:
        raise RuntimeError(f"{command[0]} exited {result.returncode}\n{result.stdout}\n{result.stderr}")
    return result.stdout


def main(binary, runtime, fixture):
    binary, runtime, fixture = (Path(value).resolve() for value in (binary, runtime, fixture))
    with tempfile.TemporaryDirectory(prefix="dependencies-cli-tool4d-") as directory:
        root = Path(directory)
        home = root / "home"
        home.mkdir()
        env = dict(os.environ, HOME=str(home), CFFIXED_USER_HOME=str(home))
        if os.name == "nt":
            env.update(USERPROFILE=str(home), LOCALAPPDATA=str(home / "AppData/Local"),
                       APPDATA=str(home / "AppData/Roaming"))
            Path(env["LOCALAPPDATA"]).mkdir(parents=True)
            Path(env["APPDATA"]).mkdir(parents=True)
        runtime_env = env.copy()
        runtime_env.pop("DEPENDENCIES_GITHUB_TOKEN", None)
        runtime_env.pop("DEPENDENCIES_GITLAB_TOKEN", None)
        expected = {"hash", "tcp", "workers", "4D Widgets", "4D SVG"}

        def prepare(name):
            project = root / name
            shutil.copytree(fixture, project)
            declarations = {"dependencies": {
                "hash": {"github": "miyako/hash", "tag": "20.0.1"},
                "tcp": {"github": "miyako/tcp", "tag": "20.0.14"},
                "workers": {"github": "miyako/workers", "tag": "20.0.23"},
                "4D Widgets": {"github": "4d/4D-Widgets", "tag": "21.5"},
            }}
            (project / "Project/Sources/dependencies.json").write_text(json.dumps(declarations), encoding="utf-8")
            return project

        def install(project, *options):
            command = [str(binary), "install", "--json", "--experimental-components-layout",
                       "--runtime-path", str(runtime), *options, str(project / "Project/Probe.4DProject")]
            return json.loads(run(command, env))

        def check_loaded(project):
            result = project / "result.json"
            if result.exists():
                result.unlink()
            command = [str(runtime), f"--project={project / 'Project/Probe.4DProject'}",
                       "--startup-method=probe", "--dataless", "--skip-onstartup"]
            run(command, runtime_env)
            loaded = set(json.loads(result.read_text(encoding="utf-8"))["components"])
            if not expected.issubset(loaded):
                raise AssertionError(f"tool4d did not load {sorted(expected - loaded)}")

        project = prepare("first")
        report = install(project)
        if not report["complete"] or set(report["resolved"]) != expected:
            raise AssertionError(f"installation did not resolve the expected graph: {report}")
        check_loaded(project)
        run([str(binary), "verify", "--json", str(project)], env)
        offline = install(project, "--offline")
        if not offline["complete"] or any(entry["status"] != "already_installed" for entry in offline["dependencies"]):
            raise AssertionError(f"offline pins were not reused: {offline}")

        manual = prepare("manual")
        (manual / "Components").mkdir()
        destination = manual / "Components/hash.4dbase"
        shutil.copytree(project / "Components/hash.4dbase", destination)
        marker = destination / "manual-preservation-marker"
        marker.write_text("preserve", encoding="utf-8")
        report = install(manual)
        hash_entry = next(entry for entry in report["dependencies"] if entry["name"] == "hash")
        if not report["complete"] or hash_entry["status"] != "unmanaged" or marker.read_text(encoding="utf-8") != "preserve":
            raise AssertionError(f"manual component was not preserved: {hash_entry}")
        check_loaded(manual)


if __name__ == "__main__":
    if len(sys.argv) != 4:
        raise SystemExit("usage: tool4d_smoke.py CLI TOOL4D REFERENCE_FIXTURE")
    main(*sys.argv[1:])
