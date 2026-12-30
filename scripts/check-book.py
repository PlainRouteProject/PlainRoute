"""Check mdBook's rendered pages and local links, including the Pages subpath."""

from html.parser import HTMLParser
from pathlib import Path
from urllib.parse import unquote, urljoin, urlsplit

ROOT = Path("target/book")
SITE = "https://plainrouteproject.github.io/PlainRoute/"
ORIGIN = urlsplit(SITE)


class Page(HTMLParser):
    def __init__(self, path):
        super().__init__()
        self.base = urljoin(SITE, path.relative_to(ROOT).as_posix())
        self.links = []
        self.ids = set()
        html = path.read_text(encoding="utf-8")
        if "{{#include " in html:
            raise SystemExit(f"{path}: unresolved mdBook include")
        self.feed(html)
        self.close()

    def handle_starttag(self, tag, attrs):
        attrs = dict(attrs)
        if "id" in attrs:
            self.ids.add(attrs["id"])
        if tag == "base":
            self.base = urljoin(self.base, attrs["href"])
        elif link := attrs.get("href") or attrs.get("src"):
            self.links.append(link)


def main():
    files = {path.relative_to(ROOT).as_posix() for path in ROOT.rglob("*") if path.is_file()}
    pages = {name: Page(ROOT / name) for name in files if name.endswith(".html")}
    errors = []
    for name in ("index.html", "404.html", "toc.html", "assets/logo-white.svg"):
        if name not in files:
            errors.append(f"Missing {name}")
    if not any(ROOT.glob("searchindex-*.js")):
        errors.append("Missing search index")
    for name, page in sorted(pages.items()):
        for link in page.links:
            target = urlsplit(urljoin(page.base, link))
            if target.netloc != ORIGIN.netloc:
                continue
            prefix = ORIGIN.path
            path = unquote(target.path.removeprefix(prefix)) or "index.html"
            if not target.path.startswith(prefix) or path not in files:
                errors.append(f"{name}: missing target {link}")
            elif target.fragment and path in pages and unquote(target.fragment) not in pages[path].ids:
                errors.append(f"{name}: missing anchor {link}")
    if errors:
        raise SystemExit("\n".join(errors))
    print(f"Checked {len(pages)} pages and {sum(len(p.links) for p in pages.values())} references")


if __name__ == "__main__":
    main()
