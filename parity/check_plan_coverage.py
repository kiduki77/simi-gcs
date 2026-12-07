"""Check that the implementation plans cover every feature in the spec index.

Rules
- Every feature in docs/spec/index.md appears in the coverage table (부록 A) of a plan.
- 제품 GCS -> docs/plan/simi-gcs.md. 제품 Studio -> docs/plan/simi-studio.md.
  제품 GCS·Studio -> both. 제품 없음 (폐기 only) -> at least one, marked 폐기.
- A row appears at most once per plan.
- The PR cell is a PR id (G3-07, S2-11) defined as a `#### <id> ` heading in the same plan,
  or the word 폐기 when the feature's 구분 is 폐기.
- Every PR heading in a plan is referenced by at least one row or is listed in 부록 B (PR without feature).

Exit 1 on any problem.
"""
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
INDEX = ROOT / "docs/spec/index.md"
PLANS = {"gcs": ROOT / "docs/plan/simi-gcs.md", "studio": ROOT / "docs/plan/simi-studio.md"}
PR_ID = re.compile(r"^[GS]\d+-\d{2}$")


def read_index():
    feats = {}
    for line in INDEX.read_text(encoding="utf-8").splitlines():
        m = re.match(r"^\| ([A-Z]{3}-\d{2}) \| (.+?) \| (.+?) \| .+? \| (.+?) \| (P\d) \|$", line)
        if m:
            fid, name, product, kind, _ = m.groups()
            feats[fid] = {"name": name, "product": product.strip(), "kind": kind.strip()}
    return feats


def read_plan(path):
    if not path.exists():
        return {"rows": {}, "dup": [], "missing": True}, set(), set()
    text = path.read_text(encoding="utf-8")
    headings = set(re.findall(r"^#### ([GS]\d+-\d{2}) ", text, re.M))
    rows = {}
    dup = []
    sec = re.split(r"^## 부록 A\b.*$", text, flags=re.M)
    cov = sec[1].split("\n## ", 1)[0] if len(sec) > 1 else ""
    for line in cov.splitlines():
        m = re.match(r"^\| ([A-Z]{3}-\d{2}) \| (.*?) \| (.*?) \| (.*?) \|", line)
        if m:
            fid, _, phase, pr = (g.strip() for g in m.groups())
            if fid in rows:
                dup.append(fid)
            rows[fid] = pr
    secb = re.split(r"^## 부록 B\b.*$", text, flags=re.M)
    nofeat = set(re.findall(r"\b([GS]\d+-\d{2})\b", secb[1].split("\n## ", 1)[0])) if len(secb) > 1 else set()
    return {"rows": rows, "dup": dup}, headings, nofeat


def main():
    sys.stdout.reconfigure(encoding="utf-8")
    feats = read_index()
    problems = []
    plans = {k: read_plan(p) for k, p in PLANS.items()}
    for k, (plan, _, _) in plans.items():
        if plan is None:
            problems.append(f"{PLANS[k].relative_to(ROOT)} missing")
    if problems:
        print("\n".join(problems))
        return 1

    want = {"GCS": ["gcs"], "Studio": ["studio"], "GCS·Studio": ["gcs", "studio"]}
    for fid, f in feats.items():
        owners = want.get(f["product"])
        if owners is None:
            if not any(fid in plans[k][0]["rows"] for k in plans):
                problems.append(f"{fid} ({f['product']}) not in any plan")
            owners = [k for k in plans if fid in plans[k][0]["rows"]]
        for k in owners:
            rows = plans[k][0]["rows"]
            if fid not in rows:
                problems.append(f"{fid} {f['name']} ({f['product']}) missing from {k} plan")
                continue
            pr = rows[fid]
            if f["kind"] == "폐기":
                if pr != "폐기" and not PR_ID.match(pr):
                    problems.append(f"{fid} in {k}: PR cell '{pr}' is neither 폐기 nor a PR id")
            elif pr == "폐기":
                problems.append(f"{fid} in {k}: marked 폐기 but 구분 is {f['kind']}")
            elif not PR_ID.match(pr):
                problems.append(f"{fid} in {k}: PR cell '{pr}' is not a PR id")
            elif pr not in plans[k][1]:
                problems.append(f"{fid} in {k}: PR {pr} has no '#### {pr} ' heading")

    for k, (plan, headings, nofeat) in plans.items():
        for fid in plan["dup"]:
            problems.append(f"{fid} appears twice in {k} plan")
        for fid in plan["rows"]:
            if fid not in feats:
                problems.append(f"{fid} in {k} plan is not in the spec index")
        used = set(plan["rows"].values())
        for h in sorted(headings - used - nofeat):
            problems.append(f"{k} PR {h} covers no feature and is not listed in 부록 B")

    total = {k: len(p[0]["rows"]) for k, p in plans.items()}
    prs = {k: len(p[1]) for k, p in plans.items()}
    print(f"features {len(feats)}; rows gcs {total['gcs']} studio {total['studio']}; PRs gcs {prs['gcs']} studio {prs['studio']}; problems {len(problems)}")
    for p in problems:
        print(p)
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
