"""Write the complete parameter name set of one firmware release (G4-22 S-ALL fixtures).

    python -X utf8 param_names.py copter <ardupilot-tree> <out-file>
    python -X utf8 param_names.py px4 <px4-tree> <out-file>

<tree> is a checkout of the release tag (git clone --depth 1 --branch <tag>). The output is
crates/ops-mission/tests/fixtures/<release>-params.txt: '#' provenance lines, then one name per
line, sorted.

copter: runs the release's own Tools/autotest/param_metadata/param_parse.py --vehicle ArduCopter
  --format xml, the generator of the published apm.pdef.xml, and keeps every param@name without
  its "ArduCopter:" prefix. param_parse reads every library, so names of features left out of a
  given build and hidden members of disabled groups are all in the set.

px4: replays the three commands of cmake/metadata.cmake target metadata_parameters
  (Tools/serial/generate_config.py, Tools/module_config/generate_params.py,
  src/lib/parameters/px_process_params.py --xml) with the same inputs: every directory of src/
  to depth 4, the generated .c files, every *.yaml under src/{modules,drivers,lib,systemcmds}
  except pwm_out_sim and linux_pwm_out. metadata_parameters does not read boards/, so the names
  of every boards/**/*.yaml with a `parameters:` key are added (board modules such as
  pwm_voltage). The scripts run in-process because the src directory list is longer than a
  Windows command line.
"""
import os
import runpy
import subprocess
import sys
import tempfile
import xml.etree.ElementTree as ET


def git_head(tree):
    sha = subprocess.run(["git", "-C", tree, "rev-parse", "HEAD"], capture_output=True, text=True,
                         check=True).stdout.strip()
    tags = subprocess.run(["git", "-C", tree, "tag", "--points-at", "HEAD"], capture_output=True,
                          text=True, check=True).stdout.split()
    # One commit carries several ArduPilot tags (Copter-4.7.3, APMrover2-stable, ...).
    release = [t for t in tags if t.startswith(("Copter-", "v"))]
    return (release or tags or ["(no tag)"])[0], sha


def copter(tree, work):
    script = os.path.join(tree, "Tools", "autotest", "param_metadata", "param_parse.py")
    subprocess.run([sys.executable, "-X", "utf8", script, "--vehicle", "ArduCopter", "--format", "xml"],
                   cwd=work, check=True, capture_output=True)
    root = ET.parse(os.path.join(work, "apm.pdef.xml")).getroot()
    names = {p.get("name").split(":", 1)[-1] for p in root.iter("param")}
    return names, [
        "Tools/autotest/param_metadata/param_parse.py --vehicle ArduCopter --format xml (apm.pdef.xml)",
    ]


def run(script, *args):
    saved = sys.argv, list(sys.path)
    sys.argv = [script, *args]
    sys.path.insert(0, os.path.dirname(script))
    try:
        runpy.run_path(script, run_name="__main__")
    except SystemExit as e:
        if e.code not in (None, 0):
            raise
    finally:
        sys.argv, sys.path[:] = saved[0], saved[1]


def px4(tree, work):
    import yaml

    def under(*parts):
        return os.path.join(tree, *parts)

    yaml_files = []
    for top in ("modules", "drivers", "lib", "systemcmds"):
        for root, _dirs, files in os.walk(under("src", top)):
            for f in files:
                path = os.path.join(root, f).replace("\\", "/")
                if f.endswith(".yaml") and "/pwm_out_sim/" not in path and "/linux_pwm_out/" not in path:
                    yaml_files.append(path)
    yaml_files.sort()
    src_dirs = []
    base = under("src").rstrip(os.sep).count(os.sep)
    for root, dirs, _files in os.walk(under("src")):
        dirs[:] = [d for d in dirs if d != "__pycache__"]
        src_dirs.append(root)
        if root.rstrip(os.sep).count(os.sep) - base >= 4:
            dirs[:] = []
    src_dirs.sort()
    gen = os.path.join(work, "generated_params_metadata")
    os.makedirs(gen, exist_ok=True)
    cwd = os.getcwd()
    os.chdir(work)
    try:
        run(under("Tools", "serial", "generate_config.py"), "--all-ports", "--ethernet",
            "--params-file", os.path.join(gen, "serial_params.c"), "--config-files", *yaml_files)
        run(under("Tools", "module_config", "generate_params.py"),
            "--params-file", os.path.join(gen, "module_params.c"),
            "--timer-config", under("boards", "px4", "fmu-v5", "src", "timer_config.cpp"),
            "--board-with-io", "--ethernet", "--config-files", *yaml_files)
        xml_path = os.path.join(work, "parameters.xml")
        run(under("src", "lib", "parameters", "px_process_params.py"),
            "--src-path", *src_dirs, gen, "--xml", xml_path)
    finally:
        os.chdir(cwd)
    generated = {p.get("name") for p in ET.parse(xml_path).getroot().iter("parameter")}
    board = set()
    for root, _dirs, files in os.walk(under("boards")):
        for f in files:
            if f.endswith(".yaml"):
                with open(os.path.join(root, f), encoding="utf-8") as fh:
                    doc = yaml.safe_load(fh)
                if isinstance(doc, dict):
                    for group in doc.get("parameters") or []:
                        board.update((group.get("definitions") or {}).keys())
    extra = sorted(board - generated)
    return generated | board, [
        "cmake/metadata.cmake target metadata_parameters, replayed (parameters.xml): "
        f"{len(generated)} names",
        f"plus boards/**/*.yaml parameters: {len(extra)} names ({' '.join(extra)})",
    ]


def tools(kind):
    """The interpreter (and for PX4 the YAML reader) that ran the generators (design review 7 D10)."""
    python = f"Python {sys.version.split()[0]}"
    if kind == "copter":
        return python
    import yaml

    return f"{python}, PyYAML {yaml.__version__}"


def main():
    kind, tree, out = sys.argv[1], os.path.abspath(sys.argv[2]), os.path.abspath(sys.argv[3])
    tag, sha = git_head(tree)
    with tempfile.TemporaryDirectory() as work:
        names, how = {"copter": copter, "px4": px4}[kind](tree, work)
    origin = "https://github.com/ArduPilot/ardupilot" if kind == "copter" else "https://github.com/PX4/PX4-Autopilot"
    header = [
        f"# {'ArduCopter' if kind == 'copter' else 'PX4'} {tag} (commit {sha}) parameter names, one per line, sorted.",
        f"# Source: git clone --depth 1 --branch {tag} {origin}",
        *[f"# Generator: {line}" for line in how],
        f"# Reproduce: python -X utf8 crates/ops-mission/tools/param_names.py {kind} <checkout> <this file>",
        f"# Tools: {tools(kind)}",
        f"# {len(names)} names. Read by every_parameter_is_classified (G4-22 Q30) and Q18.",
    ]
    with open(out, "w", encoding="utf-8", newline="\n") as f:
        f.write("\n".join(header) + "\n" + "".join(n + "\n" for n in sorted(names)))
    print(f"{out}: {len(names)} names")


main()
