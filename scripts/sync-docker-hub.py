"""Sync only the Docker Hub short description and overview from docs/docker-hub.md."""

import json
import os
from pathlib import Path
from urllib.request import Request, urlopen

HUB = "https://hub.docker.com/v2"
USER = "miladsade96"
REPOSITORY = f"{HUB}/repositories/{USER}/plainroute/"


def request(url, method="GET", data=None, token=None):
    body = json.dumps(data).encode() if data is not None else None
    req = Request(url, data=body, method=method, headers={"Content-Type": "application/json"})
    if token:
        req.add_unredirected_header("Authorization", f"Bearer {token}")
    with urlopen(req, timeout=30) as response:
        return json.load(response) if method != "PATCH" else None


def main():
    overview = Path("docs/docker-hub.md").read_text(encoding="utf-8").strip()
    description = overview.split("\n\n")[1].strip()
    if not description or "\n" in description or len(description) > 100:
        raise SystemExit("Use a single line of up to 100 characters below the title.")
    page = {"description": description, "full_description": overview}
    credentials = {"identifier": USER, "secret": os.environ["DOCKERHUB_TOKEN"]}
    token = request(f"{HUB}/auth/token", "POST", credentials)["access_token"]
    request(REPOSITORY, "PATCH", page, token)
    published = request(REPOSITORY, token=token)
    if any((published.get(key) or "").strip() != value for key, value in page.items()):
        raise SystemExit("The published Docker Hub page does not match docs/docker-hub.md.")
    print("Verified the short description and overview on Docker Hub.")


if __name__ == "__main__":
    main()
