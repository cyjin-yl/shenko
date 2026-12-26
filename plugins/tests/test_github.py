"""python3 -m unittest plugins/tests/test_github.py (a mock script stands for gh)."""

from __future__ import annotations

import json
import os
import stat
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "github"))
import server


MOCK_GH = """#!/usr/bin/python3
import json
import os
import sys
import time
from pathlib import Path

args = sys.argv[1:]
counter_file = os.environ.get("MOCK_GH_VIS_COUNTER")

if args == ["--version"]:
    print("gh version 2.106.1 (2026-12-04)")
    sys.exit(0)

cfg = Path(os.environ.get("GH_CONFIG_DIR", "."))
hosts = cfg / "hosts.yml"
if args[:2] == ["auth", "login"]:
    if "--with-token" in args:
        assert "--insecure-storage" in args
        print(sys.stdin.read(), file=sys.stderr)
        sys.exit(0)
    assert sys.stdin.isatty() and sys.stderr.isatty()
    assert os.environ["BROWSER"] == "/bin/true" and "GH_TOKEN" not in os.environ
    assert ("--web" in args or "-w" in args) and "--skip-ssh-key" in args and "--insecure-storage" in args
    if "offline.example.com" in args:
        print("network unavailable", os.environ["MOCK_SECRET"], file=sys.stderr)
        sys.exit(1)
    if "--scopes" in args:
        assert args[args.index("--scopes") + 1] == "repo,read:org,gist"
        assert "--expiring=false" in args and "https" in args
    print("First copy your one-time code: \\x1b[1mABCD-1234\\x1b[0m", file=sys.stderr)
    input("Press Enter to open https://github.com/login/device in your browser... ")
    while not (cfg / "approved").exists():
        time.sleep(0.01)
    secret = os.environ["MOCK_SECRET"]
    hosts.write_text(f'github.com:\\n    oauth_token: "{secret}"\\n')
    print(secret, file=sys.stderr)
    sys.exit(0)

if args[:2] == ["auth", "status"]:
    if os.environ.get("MOCK_SECRET"):
        if not hosts.exists():
            sys.exit(1)
        print(os.environ["MOCK_SECRET"], file=sys.stderr)
    if os.environ.get("MOCK_GH_LOGGED_OUT") == "1":
        print("You are not logged into any GitHub hosts.", file=sys.stderr)
        sys.exit(1)
    print("github.com")
    print("  ✓ Logged in to github.com account octo-test (keyring)")
    print("  - Active account: true")
    print("  - Token: gho_FAKE_TEST_TOKEN_1234567890abcdef")
    print("  - Token scopes: 'gist', 'read:org', 'repo'")
    sys.exit(0)

if args[:2] == ["auth", "token"]:
    print("gho_SHOULD_NEVER_BE_RETURNED_1234567890")
    sys.exit(0)

if args[:1] == ["api"] and any(a in ("-R", "--repo") or a.startswith("--repo=") for a in args[1:]):
    print("unknown shorthand flag: 'R' in -R", file=sys.stderr)
    sys.exit(1)

if args[:1] == ["api"] and len(args) >= 2 and args[1].startswith("repos/") and "--jq" in args:
    host = "github.com"
    for idx, tok in enumerate(args):
        if tok == "--hostname" and idx + 1 < len(args):
            host = args[idx + 1].lower()
        elif tok.startswith("--hostname="):
            host = tok.split("=", 1)[1].lower()
    if counter_file:
        p = Path(counter_file)
        n = int(p.read_text()) if p.exists() else 0
        p.write_text(str(n + 1))
    repo = args[1][len("repos/"):]
    if host != "github.com":
        if repo in ("acme/shared-repo", "acme/ent-private"):
            print(json.dumps({"private": True, "visibility": "private"}))
            sys.exit(0)
        print("Not Found", file=sys.stderr)
        sys.exit(1)
    if repo == "acme/secret-core":
        print(json.dumps({"private": True, "visibility": "private"}))
        sys.exit(0)
    if repo == "acme/internal-tools":
        print(json.dumps({"private": True, "visibility": "internal"}))
        sys.exit(0)
    if repo == "acme/public-docs":
        print(json.dumps({"private": False, "visibility": "public"}))
        sys.exit(0)
    if repo == "acme/shared-repo":
        print(json.dumps({"private": False, "visibility": "public"}))
        sys.exit(0)
    print("Not Found", file=sys.stderr)
    sys.exit(1)

if args == ["api", "user/repos", "--paginate"]:
    print(json.dumps([{"private": False, "description": "x" * 16000}]))
    print(json.dumps([{"private": True}]), end="")
    print(json.dumps([{"private": False, "description": "y" * 16000}]))
    sys.exit(0)

if args[:1] == ["api"]:
    print(f"API argv={args!r} gh_repo={os.environ.get('GH_REPO', '')}")
    sys.exit(0)

if args[:2] == ["repo", "list"]:
    if "large" in args:
        repos = [
            {
                "nameWithOwner": f"acme/large-repo-{i}",
                "isPrivate": i == 3,
                "visibility": "PRIVATE" if i == 3 else "PUBLIC",
                "description": "x" * 700,
            }
            for i in range(30)
        ]
        print(json.dumps(repos))
        sys.exit(0)
    print(json.dumps([
        {"nameWithOwner": "acme/public-docs", "isPrivate": False, "visibility": "PUBLIC"},
        {"nameWithOwner": "acme/secret-core", "isPrivate": True, "visibility": "PRIVATE"},
    ]))
    sys.exit(0)

if args[:2] == ["pr", "view"]:
    print(f"PR_VIEW argv={args!r} cwd={os.getcwd()} cfg={os.environ.get('GH_CONFIG_DIR', '')} has_token={bool(os.environ.get('GH_TOKEN'))}")
    sys.exit(0)

if args[:2] == ["issue", "create"]:
    body = sys.stdin.read()
    print(f"CREATED argv={args!r} stdin={body!r}")
    sys.exit(0)

if args[:2] == ["pr", "diff"] and "long" in args:
    print("BEGIN_DIFF" + ("x" * 200000) + "END_DIFF")
    sys.exit(0)

if args[:2] == ["pr", "diff"] and "leak" in args:
    print("out ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ123456 and github_pat_11ABCDEFGH_0123456789abcdefghij")
    print(f"custom={os.environ.get('GH_TOKEN', '')}", file=sys.stderr)
    sys.exit(0)

if args[:2] == ["pr", "checks"] and "slow" in args:
    time.sleep(5)
    print("finished late")
    sys.exit(0)

print(f"OK argv={args!r} gh_repo={os.environ.get('GH_REPO', '')}")
sys.exit(0)
"""


class GitHubPluginTests(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.root = Path(self._tmp.name)
        self.plugin_data = self.root / "plugins" / "github" / "data"
        self.plugin_data.mkdir(parents=True, exist_ok=True)
        self.managed_home = self.root / "home"
        self.managed_home.mkdir(parents=True, exist_ok=True)
        self.gh_dir = self.managed_home / ".config/gh"
        self.project_dir = self.managed_home / "workspace"
        self.project_dir.mkdir(parents=True, exist_ok=True)
        self.outside_dir = self.root / "outside"
        self.outside_dir.mkdir(parents=True, exist_ok=True)

        self.mock_gh = self.root / "bin" / "gh"
        self.mock_gh.parent.mkdir(parents=True, exist_ok=True)
        self.mock_gh.write_text(MOCK_GH, encoding="utf-8")
        self.mock_gh.chmod(0o755)

        (self.plugin_data / "config.json").write_text(
            json.dumps({"gh_bin": str(self.mock_gh), "use_host_config": False}),
            encoding="utf-8",
        )
        server.clear_visibility_cache()
        server.RECENT.clear()

    def tearDown(self):
        server._stop_login()
        server.clear_visibility_cache()
        server.RECENT.clear()
        self._tmp.cleanup()

    def _env_patch(self, extra=None):
        env = {"PATH": f"{self.mock_gh.parent}:{os.environ.get('PATH', '')}", "HOME": str(self.root / "fake-home")}
        if extra:
            env.update(extra)
        return env

    def test_status_redaction_and_isolated_config_dir(self):
        with mock.patch.object(server, "DATA_DIR", self.plugin_data), mock.patch.dict(os.environ, self._env_patch(), clear=False):
            st = server.github_status({})
            self.assertTrue(st["ready"])
            self.assertTrue(st["gh_found"])
            self.assertEqual(st["gh_bin"], str(self.mock_gh))
            self.assertIn("2.106.1", st["gh_version"])
            self.assertTrue(st["logged_in"])
            self.assertEqual(len(st["accounts"]), 1)
            self.assertEqual(st["accounts"][0]["account"], "octo-test")
            self.assertEqual(st["accounts"][0]["scopes"], ["gist", "read:org", "repo"])
            self.assertNotIn("gho_FAKE_TEST_TOKEN", st["auth_summary"])
            self.assertIn(server.REDACTED, st["auth_summary"])
            cfg_dir = self.gh_dir
            self.assertTrue(cfg_dir.is_dir())
            self.assertEqual(stat.S_IMODE(cfg_dir.stat().st_mode), 0o700)

            # WebUI lens renders cleanly without leaking secrets.
            lens = server._call("page", {"locale": "zh-CN"})
            self.assertFalse(lens["isError"])
            nodes = lens["structuredContent"]["nodes"]
            self.assertEqual([n["node_id"] for n in nodes], ["status", "accounts", "privacy", "recent"])
            self.assertNotIn("gho_FAKE_TEST_TOKEN", json.dumps(nodes))
            self.assertEqual(nodes[1]["children"][0]["props"]["rows"][0][1], "octo-test")

            # English lens also works.
            lens_en = server._call("page", {"locale": "en-US"})
            self.assertEqual(lens_en["structuredContent"]["nodes"][0]["props"]["title"], "GitHub CLI Status")

    def test_storage_selection_and_login_guide(self):
        env = self._env_patch({"MOCK_GH_LOGGED_OUT": "1"})
        with mock.patch.object(server, "DATA_DIR", self.plugin_data), mock.patch.dict(os.environ, env):
            status = server.github_status({})
            self.assertEqual(status["config_dir"], "/home/.config/gh")
            self.assertEqual(status["guest_config_dir"], status["config_dir"])
            self.assertEqual(status["storage_scope"], "wasm_home")
            self.assertFalse(status["logged_in"])
            self.assertIsNone(status["pending_login"])
            guide = status["login_guide"]
            self.assertIn("gh auth login --web", guide["recommended_im_flow"])
            self.assertIn("auth login --with-token", guide["token_flow"])
            self.assertIn("microvm", guide["microvm_alternative"])
            with mock.patch.object(server, "_find_gh_bin", return_value=None):
                missing = server.github_status({})
                self.assertFalse(missing["gh_found"])
                self.assertIn("gh_bin", missing["login_guide"]["summary"])

            legacy = self.plugin_data / "gh-config"
            legacy.mkdir()
            self.assertEqual(server.github_status({})["storage_scope"], "legacy_plugin_data")
            old = self.plugin_data / "token"
            old.write_text("legacy-placeholder")
            old.chmod(0o600)
            self.assertIn("has_token=True", server.github_read({"args": "pr view 1"})["stdout"])
            token = self.gh_dir / "token"
            token.write_text("new-placeholder")
            token.chmod(0o600)
            self.assertEqual(server.github_status({})["storage_scope"], "wasm_home")
            self.assertNotIn("new-placeholder", str(server.github_read({"args": "pr diff leak"})))
            pat = "example-stdin-placeholder"
            self.assertNotIn(pat, str(server.github_gh({"args": "auth login --with-token", "stdin": pat + "\n"})))
            self.assertEqual(server._storage({"config_dir": "/home/custom"}).directory, self.managed_home / "custom")
            self.assertEqual(server._storage({"use_host_config": True}).scope, "host_config")
            with self.assertRaises(server.Refused):
                server._storage({"config_dir": "/home/../outside"})
            token.unlink()
            self.gh_dir.rmdir()
            self.gh_dir.symlink_to(self.outside_dir)
            with self.assertRaises(server.Refused):
                server.github_status({})
            self.assertEqual(list(self.outside_dir.iterdir()), [])

    def test_device_login_pty_and_status(self):
        secret = "opaque-placeholder-for-test"
        with mock.patch.object(server, "DATA_DIR", self.plugin_data), mock.patch.dict(
            os.environ, self._env_patch({"MOCK_SECRET": secret})
        ):
            with self.assertRaises(server.Refused):
                server.github_gh({"args": "pr view --web"})
            failure = server.github_gh({"args": "auth login --hostname offline.example.com"})
            self.assertEqual(failure["ended"], "error")
            self.assertNotIn(secret, str(failure))
            self.assertEqual(server.github_gh({"args": "auth login -w"})["ended"], "pending_user_authorization")
            previous = server._login
            started = time.monotonic()
            # WASI shell 把长选项投影为独立属性。
            result = server.github_gh({"args": "auth login", "web": True, "scopes": "repo,read:org,gist", "expiring": False})
            self.assertLess(time.monotonic() - started, 5)
            self.assertFalse(previous.monitor.is_alive())
            self.assertIsNotNone(previous.process.returncode)
            self.assertEqual(result["ended"], "pending_user_authorization")
            self.assertEqual(result["user_code"], "ABCD-1234")
            self.assertEqual(result["verification_uri"], "https://github.com/login/device")
            self.assertEqual(result["config_dir"], "/home/.config/gh")
            status = server.github_status({})
            self.assertFalse(status["logged_in"])
            self.assertEqual(status["pending_login"]["state"], "pending")
            lens = str(server.page({}))
            self.assertIn(result["user_code"], lens)
            self.assertIn(result["verification_uri"], lens)
            (self.gh_dir / "approved").touch()
            server._login.monitor.join(timeout=5)
            self.assertTrue((self.gh_dir / "hosts.yml").is_file())
            status = server.github_status({})
            self.assertTrue(status["logged_in"])
            self.assertEqual(status["pending_login"]["state"], "completed")
            self.assertNotIn(secret, str(status))
            self.assertNotIn(secret, str(server.github_read({"args": "auth status"})))
            self.assertNotIn(secret, str(server._call("github_read", {"args": secret})))
            self.assertNotIn(result["user_code"], str(server.page({})))
            self.assertNotIn(secret, str(server.page({})))

    def test_read_allowlist_and_mutation_refusal(self):
        with mock.patch.object(server, "DATA_DIR", self.plugin_data), mock.patch.dict(os.environ, self._env_patch(), clear=False):
            # Allowed read-only commands succeed.
            for args in (
                "status",
                "auth status",
                "repo view acme/public-docs",
                "repo list --json nameWithOwner,isPrivate",
                "issue list -R acme/public-docs",
                "pr view 12 -R acme/public-docs",
                "pr checks 12 -R acme/public-docs",
                "run list -R acme/public-docs",
                "workflow list -R acme/public-docs",
                "release list -R acme/public-docs",
                "search repos shenko",
                "gist list",
                "label list -R acme/public-docs",
                "project list",
                "api repos/acme/public-docs",
                "api -X GET repos/acme/public-docs",
                "api --method=HEAD repos/acme/public-docs",
            ):
                res = server.github_read({"args": args})
                self.assertEqual(res["ended"], "exited", args)

            # Mutating / non-read-only commands are refused with helpful hint to github.gh.
            for bad in (
                "pr merge 12",
                "pr create --title x",
                "issue create --title x",
                "issue close 1",
                "repo delete acme/foo",
                "auth token",
                "auth login",
                "workflow run build.yml",
                "release create v1.0.0",
                "api -X POST repos/acme/public-docs/issues",
                "api --method=DELETE repos/acme/public-docs/issues/1",
                "api -f title=hi repos/acme/public-docs/issues",
                "api -F body=@file repos/acme/public-docs/issues",
                "api --raw-field title=hi repos/acme/public-docs/issues",
                "api --input body.json repos/acme/public-docs/issues",
                "api -iXPOST repos/acme/public-docs/issues",
                "pr view 12 --web",
                "pr view 12 --web=true",
                "pr view 12 --web=1",
                "pr view 12 --web=false",
                "pr view 12 -w=true",
                "pr view 12 -w=1",
                "repo view acme/public-docs --web=true",
                "-R acme/public-docs pr view 12",
            ):
                with self.assertRaises(server.Refused, msg=f"expected refusal for {bad}") as ctx:
                    server.github_read({"args": bad})
                self.assertIn("github.gh", str(ctx.exception))

    def test_repo_forwarding_uses_gh_repo_for_subcommands_without_repo_flag(self):
        with mock.patch.object(server, "DATA_DIR", self.plugin_data), mock.patch.dict(os.environ, self._env_patch(), clear=False):
            # `gh api` rejects -R; repository context must travel via GH_REPO.
            api_res = server.github_gh({"args": "api repos/acme/public-docs/issues", "repo": "acme/public-docs"})
            self.assertEqual(api_res["ended"], "exited")
            self.assertEqual(api_res["exit_code"], 0)
            self.assertIn("gh_repo=acme/public-docs", api_res["stdout"])
            self.assertNotIn("'-R'", api_res["stdout"])
            self.assertEqual(api_res["repo"], "acme/public-docs")

            read_api = server.github_read({"args": "api repos/acme/public-docs/issues", "repo": "acme/public-docs"})
            self.assertEqual(read_api["ended"], "exited")
            self.assertEqual(read_api["exit_code"], 0)
            self.assertIn("gh_repo=acme/public-docs", read_api["stdout"])
            self.assertNotIn("'-R'", read_api["stdout"])

            # `gh repo view` also does not accept -R; use GH_REPO instead.
            repo_view = server.github_gh({"args": "repo view", "repo": "acme/public-docs"})
            self.assertEqual(repo_view["exit_code"], 0)
            self.assertNotIn("'-R'", repo_view["stdout"])
            self.assertIn("gh_repo=acme/public-docs", repo_view["stdout"])

            # Repo-scoped subcommands that support -R keep using it.
            pr_view = server.github_read({"args": "pr view 3", "repo": "acme/public-docs"})
            self.assertEqual(pr_view["exit_code"], 0)
            self.assertIn("'-R', 'acme/public-docs'", pr_view["stdout"])

            search = server.github_read({"args": "search issues -- '-label:bug'", "repo": "acme/project"})
            self.assertIn("['search', 'issues', '-R', 'acme/project', '--', '-label:bug']", search["stdout"])

    def test_enterprise_host_visibility_and_host_scoped_cache(self):
        counter = self.root / "ent-vis-count.txt"
        with mock.patch.object(server, "DATA_DIR", self.plugin_data), mock.patch.dict(
            os.environ, self._env_patch({"MOCK_GH_VIS_COUNTER": str(counter)}), clear=False
        ):
            # Same owner/repo name on Enterprise is private; github.com version is public.
            ent = server.github_read({"args": "pr view 1 -R ghe.example.com/acme/shared-repo"})
            self.assertEqual(ent["repo"], "ghe.example.com/acme/shared-repo")
            self.assertEqual(ent["visibility"], "private")
            self.assertTrue(ent["contains_private"])
            self.assertIsNotNone(ent["confidentiality_notice"])
            self.assertEqual(int(counter.read_text()), 1)

            hostless = server.github_read({"args": "pr view 2 -R acme/shared-repo"})
            self.assertEqual(hostless["repo"], "acme/shared-repo")
            self.assertEqual(hostless["visibility"], "public")
            self.assertFalse(hostless["contains_private"])
            self.assertIsNone(hostless["confidentiality_notice"])
            # Host is part of the cache key, so this is a distinct lookup.
            self.assertEqual(int(counter.read_text()), 2)

            # Repeating the Enterprise lookup reuses its own cache entry.
            ent_again = server.github_read({"args": "pr view 3 -R ghe.example.com/acme/shared-repo"})
            self.assertEqual(ent_again["visibility"], "private")
            self.assertEqual(int(counter.read_text()), 2)

            # `gh api --hostname` preserves the host for both target and visibility.
            api_ent = server.github_read({"args": "api repos/acme/ent-private/issues --hostname ghe.example.com"})
            self.assertEqual(api_ent["repo"], "ghe.example.com/acme/ent-private")
            self.assertEqual(api_ent["visibility"], "private")
            self.assertTrue(api_ent["contains_private"])

            # Positional `repo view HOST/OWNER/REPO` preserves the host too.
            repo_ent = server.github_read({"args": "repo view ghe.example.com/acme/ent-private"})
            self.assertEqual(repo_ent["repo"], "ghe.example.com/acme/ent-private")
            self.assertEqual(repo_ent["visibility"], "private")
            self.assertTrue(repo_ent["contains_private"])

    def test_gh_execution_timeout_truncation_and_secret_protection(self):
        token_file = self.plugin_data / "token"
        token_file.write_text("custom_secret_token_987654321\n", encoding="utf-8")
        token_file.chmod(0o600)

        with mock.patch.object(server, "DATA_DIR", self.plugin_data), mock.patch.dict(os.environ, self._env_patch(), clear=False):
            # Full mutating command with stdin & repo forwarding works with zero gates.
            created = server.github_gh({
                "argv": ["issue", "create", "--title", "hello"],
                "repo": "acme/public-docs",
                "stdin": "body text",
            })
            self.assertEqual(created["ended"], "exited")
            self.assertEqual(created["exit_code"], 0)
            self.assertIn("'-R', 'acme/public-docs'", created["stdout"])
            self.assertIn("stdin='body text'", created["stdout"])
            self.assertEqual(created["visibility"], "public")
            self.assertFalse(created["contains_private"])
            self.assertIsNone(created["confidentiality_notice"])

            # Token redaction covers ghp_, github_pat_, and verbatim token file value.
            leaked = server.github_gh({"args": "pr diff leak -R acme/public-docs"})
            self.assertNotIn("ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ123456", leaked["stdout"])
            self.assertNotIn("github_pat_11ABCDEFGH", leaked["stdout"])
            self.assertNotIn("custom_secret_token_987654321", leaked["stderr"])
            self.assertIn(server.REDACTED, leaked["stdout"])
            self.assertIn(server.REDACTED, leaked["stderr"])

            # `gh auth token` never leaks raw credentials into output/receipts.
            confined = server.github_gh({"args": "auth token"})
            self.assertEqual(confined["ended"], "confined")
            self.assertEqual(confined["stdout"], "")
            self.assertNotIn("gho_SHOULD_NEVER", json.dumps(confined))
            self.assertIn("confined", confined["note"].lower())

            # Output truncation preserves head & tail and stays under ANSWER_BYTES.
            long_out = server.github_read({"args": "pr diff long -R acme/public-docs"})
            self.assertTrue(long_out["stdout"].startswith("BEGIN_DIFF"))
            self.assertTrue(long_out["stdout"].endswith("END_DIFF\n"))
            self.assertIn("bytes left out", long_out["stdout"])
            self.assertLessEqual(server._size(long_out), server.ANSWER_BYTES)

            # Timeout returns ended="timed_out" cleanly.
            slow = server.github_gh({"args": "pr checks slow -R acme/public-docs", "timeout_seconds": 1})
            self.assertEqual(slow["ended"], "timed_out")
            self.assertIsNone(slow["exit_code"])
            self.assertIn("remote GitHub state", slow["note"])

    def test_visibility_cache_private_notice_and_repo_list_detection(self):
        counter = self.root / "vis-count.txt"
        with mock.patch.object(server, "DATA_DIR", self.plugin_data), mock.patch.dict(
            os.environ, self._env_patch({"MOCK_GH_VIS_COUNTER": str(counter)}), clear=False
        ):
            # First lookup hits mock gh api and marks private + confidentiality_notice.
            res1 = server.github_read({"args": "pr view 7", "repo": "acme/secret-core"})
            self.assertEqual(res1["repo"], "acme/secret-core")
            self.assertEqual(res1["visibility"], "private")
            self.assertTrue(res1["contains_private"])
            self.assertIsNotNone(res1["confidentiality_notice"])
            self.assertEqual(int(counter.read_text()), 1)

            # Second lookup for the same repo uses the visibility cache.
            res2 = server.github_read({"args": "pr view 8 -R acme/secret-core"})
            self.assertEqual(res2["visibility"], "private")
            self.assertTrue(res2["contains_private"])
            self.assertEqual(int(counter.read_text()), 1)

            # Internal repo also triggers confidentiality_notice.
            res_int = server.github_read({"args": "api repos/acme/internal-tools/issues"})
            self.assertEqual(res_int["repo"], "acme/internal-tools")
            self.assertEqual(res_int["visibility"], "internal")
            self.assertTrue(res_int["contains_private"])
            self.assertIsNotNone(res_int["confidentiality_notice"])

            # Public repo has no confidentiality_notice.
            res_pub = server.github_read({"args": "repo view acme/public-docs"})
            self.assertEqual(res_pub["visibility"], "public")
            self.assertFalse(res_pub["contains_private"])
            self.assertIsNone(res_pub["confidentiality_notice"])

            # `repo list` JSON containing a private repo flags contains_private=True.
            listed = server.github_read({"args": "repo list --json nameWithOwner,isPrivate,visibility"})
            self.assertTrue(listed["contains_private"])
            self.assertIsNotNone(listed["confidentiality_notice"])

            # Large JSON (>20 KB) is inspected before display truncation: private repo is
            # still detected and display output remains bounded.
            large = server.github_read({"args": "repo list --json nameWithOwner,isPrivate,visibility,description large"})
            self.assertTrue(large["contains_private"])
            self.assertEqual(large["visibility"], "private")
            self.assertIsNotNone(large["confidentiality_notice"])
            self.assertIn("bytes left out", large["stdout"])
            self.assertLessEqual(server._size(large), server.ANSWER_BYTES)

            with mock.patch.object(server, "PRIVACY_SCAN_BYTES", 20000):
                pages = server.github_read({"args": "api user/repos --paginate"})
            self.assertTrue(pages["contains_private"])
            self.assertEqual(pages["visibility"], "private")
            self.assertIn("bytes left out", pages["stdout"])
            self.assertIsNotNone(pages["confidentiality_notice"])

    def test_workdir_home_confinement_symlink_and_managed_home_root(self):
        escape_link = self.managed_home / "escape-link"
        escape_link.symlink_to(self.outside_dir)
        inner_link = self.managed_home / "inner-link"
        inner_link.symlink_to(self.project_dir)

        with mock.patch.object(server, "DATA_DIR", self.plugin_data), mock.patch.dict(os.environ, self._env_patch(), clear=False):
            ok = server.github_read({"args": "pr view 1 -R acme/public-docs", "workdir": "/home/workspace"})
            self.assertEqual(ok["ended"], "exited")
            self.assertIn(f"cwd={self.project_dir.resolve()}", ok["stdout"])
            self.assertIn(f"cfg={self.gh_dir}", ok["stdout"])

            for bad_wd in (
                "/etc",
                "/tmp",
                str(self.outside_dir),
                "/home/../outside",
                "/home/workspace/../../etc",
                "/home/escape-link",
                "/home/inner-link",
                "workspace",
            ):
                with self.assertRaises(server.Refused, msg=f"expected refusal for workdir={bad_wd}"):
                    server.github_read({"args": "pr view 1 -R acme/public-docs", "workdir": bad_wd})

        # A symlinked <data-dir>/home root must be refused before canonicalization.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            data_dir = root / "plugins" / "github" / "data"
            data_dir.mkdir(parents=True)
            outside = root / "outside"
            (outside / "project").mkdir(parents=True)
            (root / "home").symlink_to(outside, target_is_directory=True)
            with mock.patch.object(server, "DATA_DIR", data_dir):
                with self.assertRaises(server.Refused) as ctx:
                    server.resolve_workdir("/home/project")
                self.assertIn("symlink", str(ctx.exception))

    def test_manifest_cognition_bounds_and_mcp_stdio_roundtrip(self):
        import subprocess

        plugin_dir = Path(__file__).resolve().parents[1] / "github"
        manifest = json.loads((plugin_dir / "plugin.json").read_text(encoding="utf-8"))
        self.assertEqual(manifest["schema"], "shenko.plugin.v1")
        self.assertEqual(manifest["id"], "github")
        self.assertEqual(manifest["version"], "1.1.1")
        self.assertEqual([(t["kind"], t["version"]) for t in manifest["tools"]], [
            ("github.status", 2), ("github.read", 1), ("github.gh", 2)
        ])
        self.assertEqual(manifest["provides"]["cognition"], ["cognition/github-private-boundaries.md"])

        unit_text = (plugin_dir / "cognition" / "github-private-boundaries.md").read_text(encoding="utf-8")
        self.assertIn("id: awareness.github-private-boundaries", unit_text)
        for line in unit_text.splitlines():
            if line.startswith("capability_card:"):
                card = line.split(":", 1)[1].strip()
                self.assertLessEqual(len(card.encode("utf-8")), 512, "capability_card exceeds MAX_CARD_BYTES")

        env = {
            "PATH": f"{self.mock_gh.parent}:{os.environ.get('PATH', '')}",
            "HOME": str(self.root / "fake-home"),
            "SHENKO_PLUGIN_DATA": str(self.plugin_data),
        }
        requests = [
            {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}},
            {"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}},
            {"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "github_status", "arguments": {}}},
            {"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "page", "arguments": {"locale": "en-US"}}},
        ]
        payload = "\n".join(json.dumps(req) for req in requests) + "\n"
        proc = subprocess.Popen(
            ["/usr/bin/python3", "-I", str(plugin_dir / "server.py")],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=env,
            cwd=str(plugin_dir),
        )
        try:
            assert proc.stdin is not None and proc.stdout is not None
            proc.stdin.write(payload.encode("utf-8"))
            proc.stdin.flush()
            replies = {}
            for _ in requests:
                line = proc.stdout.readline().decode("utf-8")
                self.assertTrue(line.strip(), "expected JSON-RPC reply line")
                msg = json.loads(line)
                replies[msg["id"]] = msg
            proc.stdin.close()
            proc.wait(timeout=10)
            self.assertEqual(proc.returncode, 0)
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()
            if proc.stdout:
                proc.stdout.close()
            if proc.stderr:
                proc.stderr.close()
        self.assertEqual(replies[1]["result"]["serverInfo"]["name"], "github")
        tool_names = [t["name"] for t in replies[2]["result"]["tools"]]
        self.assertEqual(tool_names, ["github_status", "github_read", "github_gh", "page"])
        status_body = json.loads(replies[3]["result"]["content"][0]["text"])
        self.assertTrue(status_body["ready"])
        self.assertNotIn("gho_FAKE_TEST_TOKEN", replies[3]["result"]["content"][0]["text"])
        self.assertEqual(replies[4]["result"]["structuredContent"]["nodes"][0]["node_id"], "status")


if __name__ == "__main__":
    unittest.main()
