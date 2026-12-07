# `python -m pytest parity` (parity.yml) installs only pytest. Scenarios and the
# runner's own tests need parity/requirements.txt, so they run in sitl-e2e.yml.
collect_ignore = ["scenarios", "tests"]
