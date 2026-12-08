"""docs/spec/parts/*.md에서 기능 색인 docs/spec/index.md를 만든다.

사용: python parity/build_spec_index.py [--check]
--check는 쓰지 않고 지금 index.md와 다르면 종료 코드 1을 낸다.
"""

import re
import sys
from collections import Counter
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
PARTS = ROOT / "docs" / "spec" / "parts"
INDEX = ROOT / "docs" / "spec" / "index.md"
ORDER = ["ops", "mis", "rec", "flt", "dep", "plt", "stu"]
FIELDS = {"제품·위치": "place", "구분": "kind", "우선순위": "priority", "사용자": "user"}


def parse(md: Path) -> tuple[str, list[dict]]:
    text = md.read_text(encoding="utf-8")
    title = re.search(r"^## (.+)$", text, re.M).group(1).strip()
    features = []
    for block in re.split(r"^(?=#### )", text, flags=re.M)[1:]:
        head = re.match(r"#### ([A-Z]+-\d+) (.+)", block)
        row = {"id": head.group(1), "name": head.group(2).strip()}
        for label, key in FIELDS.items():
            found = re.search(rf"^- {label}: (.+)$", block, re.M)
            row[key] = found.group(1).strip() if found else ""
        row["product"] = re.split(r"[ >(,]", row["place"].strip())[0] if row["place"] else ""
        row["priority"] = row["priority"][:2]
        features.append(row)
    return title, features


def render() -> str:
    sections, totals = [], Counter()
    for key in ORDER:
        title, rows = parse(PARTS / f"{key}.md")
        totals.update(f"구분:{r['kind']}" for r in rows)
        totals.update(f"우선순위:{r['priority']}" for r in rows)
        totals.update(f"제품:{r['product']}" for r in rows)
        lines = [f"## {title}", "", f"- 본문: [`parts/{key}.md`](parts/{key}.md)", "",
                 "| ID | 기능 | 제품 | 사용자 | 구분 | 우선순위 |", "| --- | --- | --- | --- | --- | --- |"]
        lines += [f"| {r['id']} | {r['name']} | {r['product']} | {r['user']} | {r['kind']} | {r['priority']} |" for r in rows]
        sections.append("\n".join(lines))
    n = sum(v for k, v in totals.items() if k.startswith("구분:"))
    summary = [
        "# 기능 색인",
        "",
        "- 이 파일은 `python parity/build_spec_index.py`가 만든다. 손으로 고치지 않는다.",
        "- 안전 불변식: [부록 A](parts/appendix-a.md)(명령), [부록 B](parts/appendix-b.md)(시동 상태 차단), "
        "[부록 C](parts/appendix-c.md)(임무 업로드 관문).",
        f"- 기능 {n}개. " + ", ".join(f"{k.split(':')[1]} {v}" for k, v in sorted(totals.items()) if k.startswith("제품:")),
        "- 구분: " + ", ".join(f"{k.split(':')[1]} {totals[k]}" for k in ("구분:유지", "구분:개선", "구분:신규", "구분:폐기")),
        "- 우선순위: " + ", ".join(f"{k.split(':')[1]} {totals[k]}" for k in ("우선순위:P0", "우선순위:P1", "우선순위:P2")),
        "",
    ]
    return "\n".join(summary) + "\n" + "\n\n".join(sections) + "\n"


def main() -> int:
    sys.stdout.reconfigure(encoding="utf-8")
    content = render()
    if "--check" in sys.argv:
        current = INDEX.read_text(encoding="utf-8") if INDEX.exists() else ""
        if current != content:
            print("docs/spec/index.md가 parts와 다르다. build_spec_index.py를 다시 돌린다.")
            return 1
        return 0
    INDEX.write_text(content, encoding="utf-8")
    print(content.split("\n\n")[0])
    return 0


if __name__ == "__main__":
    sys.exit(main())
