"""Exercise the loopback setup service in Chromium with an isolated profile."""

import argparse
import os
import re
import select
import subprocess
import time
import urllib.parse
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
        # Capture browser launches locally. Never submit real account credentials.
        for name in ("open", "xdg-open"):
            opener = cwd / name
            opener.write_text("""#!/bin/sh
printf '%s' "$1" > "$HOME/launch"
""")
            opener.chmod(0o700)
        env["PATH"] = str(cwd) + os.pathsep + env["PATH"]
        env["YOLOP_CHATGPT_SIGN_IN"] = "codex"
        proc = subprocess.Popen(
            cmd + ["setup", "ui"],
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

            official_logo = (
                Path(__file__).resolve().parents[1] / "logo.svg"
            ).read_text()

            def snap(name, page=page):
                assert page.locator("header .brand svg").evaluate(
                    """(svg, source) => {
                        const template = document.createElement("template");
                        template.innerHTML = source;
                        return svg.isEqualNode(template.content.firstElementChild);
                    }""",
                    official_logo,
                ), name
                if args.out:
                    page.screenshot(path=args.out / (name + ".png"), full_page=True)
                assert page.evaluate(
                    "document.documentElement.scrollWidth <= innerWidth"
                ), name
                assert all(
                    key not in page.content() for key in ("secret-test", "dummy-key")
                )

            assert page.goto(link[:-1]).status == 403
            snap("invalid-link")
            assert page.goto(link).status == 200

            def link_to(text):
                page.get_by_role("link", name=text, exact=True).click()

            def click(text):
                page.get_by_role("button", name=text, exact=True).click()

            snap("settings")
            link_to("Agent")
            snap("agent")
            page.locator("[value=protective]").check()
            page.locator("select[name=worktrees]").select_option("always")
            page.locator("[name=turns]").fill("8")
            page.locator("[name=tokens]").fill("120000")
            page.locator("[name=seconds]").fill("90")
            click("Save settings")
            assert "Settings saved." in page.inner_text("body")
            assert 'approval_mode = "protective"' in path.read_text()
            assert 'worktrees = "always"' in path.read_text()
            link_to("Agent")
            assert page.locator("[name=turns]").input_value() == "8"
            page.get_by_text("Reset section").click()
            click("Confirm reset")
            assert "continuation_max_turns" not in path.read_text()
            link_to("App")
            snap("app")
            page.locator("[name=attribution]").uncheck()
            page.locator("[name=theme]").select_option(index=1)
            page.locator("[name=speed]").select_option("flex")
            click("Save settings")
            assert "attribution = false" in path.read_text()
            assert 'speed = "flex"' in path.read_text()
            assert "dummy-key" in path.read_text()
            assert "Manage Anthropic" in page.content()
            link_to("＋ Add provider")
            page.get_by_role("link", name="OpenAI API key").click()
            page.locator("input[name=token]").fill("discard-me")
            link_to("← Back")
            assert "discard-me" not in page.url + path.read_text()
            link_to("＋ Add provider")
            page.get_by_role("link", name="Custom endpoint").click()
            before = path.read_text()
            page.locator("input[name=base_url]").fill("ftp://localhost")
            page.locator("input[name=model]").fill("fixture")
            page.locator("input[name=token]").fill("rejected-key")
            click("Save changes")
            assert page.get_by_role("alert").is_visible()
            assert "rejected-key" not in page.content()
            assert path.read_text() == before
            page.locator("input[name=base_url]").fill(url)
            page.locator("input[name=model]").fill("fixture")
            click("Save changes")
            assert 'default_provider = "anthropic"' in path.read_text()
            assert url in path.read_text()
            link_to("Change")
            page.get_by_role("link", name="OpenRouter").click()
            click("Set default")
            assert 'default_provider = "openrouter"' in path.read_text()
            assert "Default updated" in page.locator("body").inner_text()
            link_to("Favorite models")

            def check_model_buttons():
                rows = page.locator(".entry").evaluate_all(
                    """rows => rows.map(row => Array.from(row.querySelectorAll("button"),
                        button => {
                            const {x, y, width, height} = button.getBoundingClientRect();
                            return [x, y, width, height];
                        }))"""
                )
                assert rows
                for row in rows:
                    assert len(row) == 3
                    assert len({tuple(button[1:]) for button in row}) == 1, row
                    assert [b[0] for b in row] == [b[0] for b in rows[0]], row

            check_model_buttons()
            snap("models")
            page.locator(".entry").last.get_by_title("Move up").click()
            assert "muse-spark" in page.locator(".entry").first.inner_text()
            page.locator(".entry").first.get_by_title("Remove").click()
            assert "muse-spark" not in path.read_text()
            link_to("Add model")
            page.locator("select[name=source]").select_option("custom")
            page.get_by_label("Model name or ID").fill("fix")
            click("Search")
            snap("catalog")
            click("Add")
            assert "fixture" in page.locator(".entry").last.inner_text()
            link_to("Add model")
            page.locator("select[name=source]").select_option("openrouter")
            page.get_by_label("Model name or ID").fill("vendor/demo:free")
            click("Add exact ID")
            assert "demo:free" in path.read_text()
            page.set_viewport_size({"width": 390, "height": 844})
            check_model_buttons()
            snap("phone-models")
            link_to("Providers")
            snap("phone-settings")
            for section in ["Agent", "App"]:
                link_to(section)
                snap("phone-" + section.lower())
            link_to("Providers")
            for name in ["OpenRouter", "Custom endpoint", "Anthropic"]:
                link_to("Manage " + name)
                page.get_by_text("Disconnect " + name, exact=True).click()
                click("Confirm logout")
            assert (
                "secret-test" not in path.read_text()
                and "dummy-key" not in path.read_text()
            )
            assert page.get_by_role("link", name="Use my ChatGPT").is_visible()
            page.goto(link)
            snap("phone-welcome")
            page.set_viewport_size({"width": 1160, "height": 850})
            snap("welcome")
            page.get_by_role("link", name="Use an API key").click()
            snap("keys")
            page.get_by_role("link", name="OpenRouter").click()
            assert page.locator("input[name=token]").is_visible()
            snap("openrouter")
            before = path.read_text()
            click("Sign in with OpenRouter")
            launch = Path(env["HOME"]) / "launch"
            for _ in range(100):
                if launch.exists() and launch.read_text().startswith(
                    "https://openrouter.ai/"
                ):
                    break
                time.sleep(0.05)
            auth = urllib.parse.urlparse(launch.read_text())
            assert auth.hostname == "openrouter.ai"
            params = urllib.parse.parse_qs(auth.query)
            assert params["code_challenge_method"] == ["S256"]
            callback = params["callback_url"][0]
            assert urllib.parse.urlparse(callback).hostname == "127.0.0.1"
            tab = browser.new_page(viewport={"width": 1160, "height": 850})
            assert tab.goto(callback + "?error=access_denied").status == 400
            assert "OpenRouter" in tab.locator("h1").inner_text()
            assert "Access wasn’t granted" in tab.locator("article").inner_text()
            assert (
                tab.locator("style").text_content()
                == page.locator("style").text_content()
            )
            snap("callback", tab)
            tab.set_viewport_size({"width": 390, "height": 844})
            snap("phone-callback", tab)
            tab.close()
            page.get_by_text("Couldn’t sign in to OpenRouter").wait_for()
            snap("denied")
            click("Return to setup")
            assert path.read_text() == before
            page.get_by_role("link", name="Use my ChatGPT").click()
            assert page.locator("input[name=token]").count() == 0
            assert page.get_by_role("button", name="Use a device code").is_visible()
            snap("chatgpt")
            click("Sign in with ChatGPT")
            click("Cancel sign-in")
            assert path.read_text() == before
            page.get_by_role("link", name="Use a local server").click()
            page.locator("input[name=base_url]").fill(url)
            page.locator("input[name=token]").fill("hidden-key")
            page.locator("input[name=model]").fill("fixture")
            page.locator("button[value=save]").click()
            assert proc.poll() is None
            assert "Connection saved" in page.inner_text("body")
            snap("first-save")
            link_to("Agent")
            link_to("Providers")
            click("Done")
            assert proc.wait(5) == 0
            assert (
                "hidden-key" in path.read_text() and "hidden-key" not in page.content()
            )
            browser.close()
            print(
                "Web onboarding, OAuth recovery, settings, favorites and logout verified."
            )
        finally:
            if proc.poll() is None:
                proc.terminate()
                proc.wait()


if __name__ == "__main__":
    main()
