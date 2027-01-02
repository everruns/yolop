"""Exercise the loopback setup service in Chromium with an isolated profile."""

import argparse
import re
import select
import subprocess
from pathlib import Path

from playwright.sync_api import sync_playwright
from provider_smoke import profile


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, help="Save desktop and phone screenshots")
    parser.add_argument("--chromium", help="Use an installed Chromium executable")
    args = parser.parse_args()
    if args.out:
        args.out.mkdir(parents=True, exist_ok=True)
    with sync_playwright() as pw, profile() as (cmd, env, cwd, path, url):
        path.write_text("""default_provider = "anthropic"
[tokens]
anthropic="secret-test"
openrouter="dummy-key"
[[models]]
provider="anthropic"
model="claude-sonnet-4-6"
[[models]]
provider="openrouter"
model="meta/muse-spark-1.3-contributor"
""")
        proc = subprocess.Popen(
            cmd + ["setup", "web"],
            cwd=cwd,
            env=env,
            stderr=subprocess.PIPE,
            stdout=subprocess.PIPE,
            text=True,
        )
        try:
            assert select.select([proc.stderr], [], [], 15)[0], "setup URL timeout"
            link = proc.stderr.readline().strip().removeprefix("Open local setup: ")
            assert re.fullmatch(
                r"http://127\.0\.0\.1:\d+/setup\?t=[a-zA-Z0-9]{33}", link
            )
            browser = pw.chromium.launch(executable_path=args.chromium)
            page = browser.new_page(viewport={"width": 1160, "height": 850})
            page.set_default_timeout(10000)

            def snap(name):
                if args.out:
                    page.screenshot(path=args.out / (name + ".png"), full_page=True)
                assert page.evaluate(
                    "document.documentElement.scrollWidth <= innerWidth"
                ), name
                assert all(
                    key not in page.content() for key in ("secret-test", "dummy-key")
                )

            assert page.goto(link[:-1]).status == 403
            assert page.goto(link).status == 200
            snap("split")
            page.locator("button[value=openai]").click()
            snap("openai")
            page.locator("input[name=token]").fill("discard-me")
            page.locator("button[value=codex]").click()
            assert page.locator("[name=token]").count() == 0
            assert "discard-me" not in page.url + path.read_text()
            page.get_by_text("Grid", exact=True).click()
            snap("grid")
            page.locator("button[value=custom]").click()
            assert page.locator("[name=base_url]").is_visible()
            before = path.read_text()
            page.locator("input[name=base_url]").fill("ftp://localhost")
            page.locator("input[name=token]").fill("rejected-key")
            page.locator("button[value=save]").click()
            assert page.get_by_role("alert").is_visible()
            assert page.locator("input[name=base_url]").is_visible()
            assert "rejected-key" not in page.content()
            assert path.read_text() == before
            page.get_by_text("List", exact=True).click()
            page.locator(".row > summary").first.click()
            snap("list")
            page.get_by_text("Model menu", exact=True).click()
            snap("models")
            page.locator(".entry").last.get_by_title("Move up").click()
            assert "muse-spark" in page.locator(".entry").first.inner_text()
            page.locator(".entry").first.get_by_title("Remove").click()
            assert "muse-spark" not in path.read_text()
            page.get_by_label("Model reference").fill("openrouter/vendor/demo:free")
            page.get_by_text("Add model", exact=False).click()
            assert "demo:free" in path.read_text()
            page.set_viewport_size({"width": 390, "height": 844})
            snap("phone-models")
            page.get_by_text("Providers", exact=True).click()
            snap("phone-split")
            page.get_by_text("Grid", exact=True).click()
            snap("phone-grid")
            page.get_by_text("List", exact=True).click()
            page.locator(".row > summary").first.click()
            snap("phone-list")
            page.get_by_text("Disconnect Anthropic").click()
            page.get_by_role("button", name="Confirm logout").click()
            assert "secret-test" not in path.read_text()
            page.locator(".row > summary").filter(has_text="OpenRouter").click()
            page.get_by_text("Disconnect OpenRouter").click()
            page.get_by_role("button", name="Confirm logout").click()
            assert "dummy-key" not in path.read_text()
            page.get_by_text("Split", exact=True).click()
            assert page.get_by_role("button", name="Connect provider").is_visible()
            assert "llmsim" not in page.content()
            snap("disconnected")
            page.locator("button[value=custom]").click()
            page.locator("input[name=base_url]").fill(url)
            page.locator("input[name=token]").fill("hidden-key")
            page.locator("input[name=model]").fill("fixture")
            page.locator("button[value=save]").click()
            assert proc.wait(5) == 0
            assert (
                "hidden-key" in path.read_text() and "hidden-key" not in page.content()
            )
            browser.close()
            print("Web setup layouts, model edits, logout and saving verified.")
        finally:
            if proc.poll() is None:
                proc.terminate()
                proc.wait()


if __name__ == "__main__":
    main()
