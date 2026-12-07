import extract
import pytest


@pytest.mark.needs_old_repo
def test_table_is_current():
    try:
        changes = extract.diff_against_table(extract.fresh_rows())
    except extract.ExtractError as err:
        pytest.fail(f"table_is_current cannot run: {err}", pytrace=False)
    assert not changes, (
        "table.tsv no longer matches the old code. Regenerate with "
        "`python parity/error_semantics/extract.py --write`.\n" + "\n".join(changes[:40])
    )
