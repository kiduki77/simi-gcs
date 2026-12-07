def pytest_configure(config):
    config.addinivalue_line(
        "markers",
        "needs_old_repo: reads the old Python repo from $OLD_GCS. CI has no copy, so it deselects these with -m 'not needs_old_repo'.",
    )
