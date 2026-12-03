"""Unit tests: synthetic data, no network, no device."""

import json
import os
import plistlib
import subprocess
import zipfile

import pytest
from click.testing import CliRunner

from cli_anything.iloader.core import ipa as ipa_mod
from cli_anything.iloader.core.session import Session
from cli_anything.iloader.utils import iloader_backend as backend


def make_ipa(path, bundle_id="com.example.app", extensions=()):
    info = {
        "CFBundleIdentifier": bundle_id,
        "CFBundleName": "Example",
        "CFBundleShortVersionString": "1.2.3",
        "CFBundleVersion": "45",
        "MinimumOSVersion": "15.0",
    }
    with zipfile.ZipFile(path, "w") as zf:
        zf.writestr("Payload/Example.app/Info.plist", plistlib.dumps(info))
        for ext in extensions:
            zf.writestr(f"Payload/Example.app/PlugIns/{ext}/Info.plist", b"x")
    return str(path)


@pytest.fixture
def sess_path(tmp_path):
    return str(tmp_path / "session.json")


class TestSession:
    def test_defaults(self, sess_path):
        s = Session(sess_path)
        assert s.state["email"] is None
        assert s.state["anisette"] == "ani.iloader.app"
        assert not s.modified

    def test_mutate_and_save_roundtrip(self, sess_path):
        s = Session(sess_path)
        s.mutate(email="a@b.c", device="UDID1")
        assert s.modified
        s.save()
        s2 = Session(sess_path)
        assert s2.state["email"] == "a@b.c"
        assert s2.state["device"] == "UDID1"

    def test_undo_redo(self, sess_path):
        s = Session(sess_path)
        s.mutate(device="A")
        s.mutate(device="B")
        assert s.undo() and s.state["device"] == "A"
        assert s.redo() and s.state["device"] == "B"

    def test_undo_empty(self, sess_path):
        assert Session(sess_path).undo() is False

    def test_redo_empty(self, sess_path):
        assert Session(sess_path).redo() is False

    def test_redo_cleared_after_new_mutation(self, sess_path):
        s = Session(sess_path)
        s.mutate(device="A")
        s.undo()
        s.mutate(device="C")
        assert s.redo() is False

    def test_history_capped(self, sess_path):
        s = Session(sess_path)
        for i in range(60):
            s.record({"n": i})
        assert len(s.state["history"]) == 50
        assert s.state["history"][-1] == {"n": 59}

    def test_status_never_contains_password(self, sess_path, monkeypatch):
        monkeypatch.setenv("ILOADER_PASSWORD", "hunter2-secret")
        status = Session(sess_path).status()
        assert status["password_env_set"] is True
        assert "hunter2-secret" not in json.dumps(status)


class TestIpa:
    def test_inspect(self, tmp_path):
        p = make_ipa(tmp_path / "a.ipa", extensions=["Share.appex", "Widget.appex"])
        info = ipa_mod.inspect_ipa(p)
        assert info["bundle_id"] == "com.example.app"
        assert info["version"] == "1.2.3"
        assert info["min_ios"] == "15.0"
        assert info["extensions"] == ["Share.appex", "Widget.appex"]

    def test_missing_file(self, tmp_path):
        with pytest.raises(ValueError, match="not found"):
            ipa_mod.inspect_ipa(str(tmp_path / "nope.ipa"))

    def test_not_a_zip(self, tmp_path):
        p = tmp_path / "bad.ipa"
        p.write_bytes(b"hello")
        with pytest.raises(ValueError, match="not a zip"):
            ipa_mod.inspect_ipa(str(p))

    def test_no_info_plist(self, tmp_path):
        p = tmp_path / "empty.ipa"
        with zipfile.ZipFile(p, "w") as zf:
            zf.writestr("readme.txt", "x")
        with pytest.raises(ValueError, match="Info.plist"):
            ipa_mod.inspect_ipa(str(p))


class TestBackend:
    def test_account_args_requires_email(self):
        with pytest.raises(backend.BackendError, match="No Apple ID"):
            backend.account_args(None, "x")

    def test_account_args_requires_password(self, monkeypatch):
        monkeypatch.delenv("ILOADER_PASSWORD", raising=False)
        with pytest.raises(backend.BackendError, match="ILOADER_PASSWORD"):
            backend.account_args("a@b.c", "x")

    def test_account_args_ok_never_includes_password(self, monkeypatch):
        monkeypatch.setenv("ILOADER_PASSWORD", "secret-pw")
        args = backend.account_args("a@b.c", "srv")
        assert args == ["--email", "a@b.c", "--anisette", "srv"]

    def test_missing_helper(self, monkeypatch):
        monkeypatch.setenv("ILOADER_HELPER", "")
        monkeypatch.setattr(backend.shutil, "which", lambda _n: None)
        monkeypatch.setattr(backend.glob, "glob", lambda _p: [])
        with pytest.raises(backend.BackendError, match="cargo build"):
            backend.find_helper()


class TestPackSignedApp:
    def test_packs_and_keeps_modes(self, tmp_path):
        src = tmp_path / "src.ipa"
        with zipfile.ZipFile(src, "w") as zf:
            exe = zipfile.ZipInfo("Payload/Example.app/Example")
            exe.external_attr = 0o100755 << 16
            zf.writestr(exe, b"bin")
        app = tmp_path / "src.ipa_extracted" / "Payload" / "Example.app"
        (app / "_CodeSignature").mkdir(parents=True)
        (app / "Example").write_bytes(b"signed-bin")
        (app / "_CodeSignature" / "CodeResources").write_bytes(b"sig")
        (app / "Info.plist").write_bytes(plistlib.dumps({"CFBundleIdentifier": "com.x.TEAM"}))
        out = tmp_path / "out.ipa"
        info = ipa_mod.pack_signed_app(str(app), str(src), str(out))
        assert info["bundle_id"] == "com.x.TEAM"
        with zipfile.ZipFile(out) as zf:
            assert zf.read("Payload/Example.app/Example") == b"signed-bin"
            assert zf.getinfo("Payload/Example.app/Example").external_attr >> 16 == 0o100755
            assert zf.getinfo("Payload/Example.app/_CodeSignature/CodeResources").external_attr >> 16 == 0o644
        assert not (tmp_path / "src.ipa_extracted").exists()

    def test_rejects_unexpected_location(self, tmp_path):
        with pytest.raises(ValueError, match="Unexpected"):
            ipa_mod.pack_signed_app(str(tmp_path), str(tmp_path / "x.ipa"), str(tmp_path / "o.ipa"))


class TestCli:
    def _run(self, sess_path, *args):
        from cli_anything.iloader import iloader_cli

        iloader_cli._session = None
        return CliRunner().invoke(iloader_cli.cli, ["--session", sess_path, *args])

    def test_json_status(self, sess_path):
        r = self._run(sess_path, "--json", "session", "status")
        assert r.exit_code == 0, r.output
        assert json.loads(r.output)["email"] is None

    def test_auto_save(self, sess_path):
        r = self._run(sess_path, "session", "set-account", "X@Y.com")
        assert r.exit_code == 0, r.output
        assert json.load(open(sess_path))["email"] == "x@y.com"

    def test_dry_run_does_not_save(self, sess_path):
        r = self._run(sess_path, "--dry-run", "session", "set-account", "x@y.com")
        assert r.exit_code == 0, r.output
        assert not os.path.exists(sess_path)

    def test_revoke_requires_yes(self, sess_path):
        r = self._run(sess_path, "--json", "account", "revoke-cert", "123")
        assert r.exit_code == 1
        assert "--yes" in r.output

    def test_export_pairing_without_device(self, sess_path, tmp_path):
        r = self._run(sess_path, "--json", "device", "export-pairing", str(tmp_path / "p.plist"))
        assert r.exit_code == 1
        assert "No device" in r.output

    def test_export_pairing_refuses_overwrite(self, sess_path, tmp_path):
        out = tmp_path / "p.plist"
        out.write_text("keep me")
        r = self._run(sess_path, "--json", "device", "export-pairing", str(out), "--udid", "X")
        assert r.exit_code == 1
        assert "--force" in r.output
        assert out.read_text() == "keep me"

    def test_sign_refuses_overwrite(self, sess_path, tmp_path):
        p = make_ipa(tmp_path / "a.ipa")
        (tmp_path / "a-signed.ipa").write_text("keep me")
        r = self._run(sess_path, "--json", "sign", p)
        assert r.exit_code == 1
        assert "--force" in r.output
        assert (tmp_path / "a-signed.ipa").read_text() == "keep me"

    def test_sign_without_account(self, sess_path, tmp_path):
        p = make_ipa(tmp_path / "a.ipa")
        r = self._run(sess_path, "--json", "sign", p, str(tmp_path / "out.ipa"))
        assert r.exit_code == 1
        assert "No Apple ID" in r.output

    def test_place_pairing_without_device(self, sess_path):
        r = self._run(sess_path, "--json", "device", "place-pairing", "SideStore")
        assert r.exit_code == 1
        assert "No device" in r.output

    def test_export_pairing_forwards_absolute_path_and_session_device(
        self, sess_path, tmp_path, monkeypatch
    ):
        calls = []
        monkeypatch.setattr(backend, "run_helper", lambda args, timeout=300: calls.append((args, timeout)) or {})
        monkeypatch.chdir(tmp_path)
        self._run(sess_path, "session", "select-device", "U1")
        r = self._run(sess_path, "--json", "device", "export-pairing")
        assert r.exit_code == 0, r.output
        out = os.path.join(str(tmp_path), "pairingFile.plist")
        # Waiting on the device's Trust prompt needs more than the default 300 s.
        assert calls == [(["export-pairing", out, "--udid", "U1"], 900)]

    def test_helper_timeout_is_a_clean_json_error(self, sess_path, monkeypatch):
        def slow(cmd, **kwargs):
            raise subprocess.TimeoutExpired(cmd, kwargs["timeout"])

        monkeypatch.setattr(backend, "find_helper", lambda: "iloader-helper")
        monkeypatch.setattr(backend.subprocess, "run", slow)
        r = self._run(sess_path, "--json", "device", "place-pairing", "SideStore", "--udid", "U1")
        assert r.exit_code == 1
        assert json.loads(r.stdout) == {"error": "helper `place-pairing` timed out after 900s"}
        assert "tap Trust" in r.stderr, "the hint must stay off stdout, which carries the JSON"

    def test_export_pairing_forwards_force(self, sess_path, tmp_path, monkeypatch):
        calls = []
        monkeypatch.setattr(backend, "run_helper", lambda args, timeout=300: calls.append(args) or {})
        out = tmp_path / "p.plist"
        out.write_text("old")
        r = self._run(sess_path, "--json", "device", "export-pairing", str(out), "--udid", "U1", "--force")
        assert r.exit_code == 0, r.output
        assert calls == [["export-pairing", str(out), "--udid", "U1", "--force"]]

    @pytest.mark.parametrize(
        "bundle_id, embeds", [("com.rileytestut.AltStore", True), ("com.example.app", False)]
    )
    def test_install_embeds_full_pairing_only_for_altstore(
        self, sess_path, tmp_path, monkeypatch, bundle_id, embeds
    ):
        calls = []
        monkeypatch.setattr(backend, "run_helper", lambda args, timeout=300: calls.append((args, timeout)) or {})
        monkeypatch.setenv("ILOADER_PASSWORD", "pw")
        self._run(sess_path, "session", "set-account", "a@b.c")
        p = make_ipa(tmp_path / "a.ipa", bundle_id=bundle_id)
        r = self._run(sess_path, "--json", "install", p, "--udid", "U1")
        assert r.exit_code == 0, r.output
        [(args, timeout)] = calls
        assert ("--embed-pairing" in args) == embeds
        assert timeout == 900
        assert ("tap Trust" in r.stderr) == embeds, "only AltStore can wait for Trust"

    def test_repl_split_keeps_windows_paths(self):
        from cli_anything.iloader.iloader_cli import _split_line

        line = r'device export-pairing C:\Users\me\p.plist --out "C:\My Dir\x.plist"'
        assert _split_line(line, windows=True) == [
            "device", "export-pairing", r"C:\Users\me\p.plist", "--out", r"C:\My Dir\x.plist",
        ]
        # Quotes inside a word are removed and group spaces, as in the one-shot CLI.
        line = r'ipa fetch-sidestore --dest="C:\My Dir" --anisette="ani.sidestore.io" "" # x'
        assert _split_line(line, windows=True) == [
            "ipa", "fetch-sidestore", r"--dest=C:\My Dir", "--anisette=ani.sidestore.io", "", "#", "x",
        ]
        assert _split_line("ipa info 'a b.ipa'", windows=False) == ["ipa", "info", "a b.ipa"]
        with pytest.raises(ValueError):
            _split_line('ipa info "a b.ipa', windows=True)

    def test_repl_survives_unclosed_quote_and_saves(self, sess_path, monkeypatch):
        from cli_anything.iloader.utils import repl_skin

        lines = iter(["session select-device U9", 'ipa info "a b.ipa'])
        errors = []

        class FakeSkin:
            def __init__(self, *args, **kwargs):
                pass

            def get_input(self, *args, **kwargs):
                try:
                    return next(lines)
                except StopIteration:
                    raise EOFError

            def error(self, message):
                errors.append(message)

            def __getattr__(self, name):
                return lambda *args, **kwargs: None

        from cli_anything.iloader import iloader_cli

        monkeypatch.setattr(repl_skin, "ReplSkin", FakeSkin)
        # repl() sets this global; restore it so later tests auto-save again.
        monkeypatch.setattr(iloader_cli, "_repl_mode", False)
        r = self._run(sess_path, "repl")
        assert r.exit_code == 0, r.output
        assert errors and "quotation" in errors[0]
        assert json.load(open(sess_path))["device"] == "U9"

    def test_install_without_device(self, sess_path, tmp_path):
        p = make_ipa(tmp_path / "a.ipa")
        r = self._run(sess_path, "--json", "install", p)
        assert r.exit_code == 1
        assert "No device" in r.output

    def _fake_sidestore(self, monkeypatch, tmp_path, fail_pairing=False):
        """Stub the download and helper; return the list of helper calls."""
        calls = []

        def fake_download(dest, flavor, nightly, max_bytes=None):
            bundle_id = "com.kdt.livecontainer" if flavor == "livecontainer" else "com.SideStore.SideStore"
            path = make_ipa(os.path.join(dest, "SideStore.ipa"), bundle_id=bundle_id)
            return {"url": f"https://x/{flavor}", "path": path, "size": 1, "complete": True}

        def fake_helper(args, timeout=300):
            calls.append(args)
            if args[0] == "place-pairing" and fail_pairing:
                raise backend.BackendError("house arrest failed")
            return {"bundleId": "com.SideStore.SideStore.TEAM"} if args[0] == "place-pairing" else {"installed": args[1], "teamId": "TEAM"}

        monkeypatch.setattr(ipa_mod, "download_sidestore", fake_download)
        monkeypatch.setattr(backend, "run_helper", fake_helper)
        monkeypatch.setenv("ILOADER_PASSWORD", "pw")
        return calls

    def test_install_sidestore_installs_then_places_pairing(self, sess_path, tmp_path, monkeypatch):
        calls = self._fake_sidestore(monkeypatch, tmp_path)
        self._run(sess_path, "session", "set-account", "a@b.c")
        r = self._run(sess_path, "--json", "install-sidestore", "--live-container", "--udid", "U1")
        assert r.exit_code == 0, r.output
        assert [c[0] for c in calls] == ["install", "place-pairing"]
        # By bundle id, so a same-named copy from another Apple ID cannot make it ambiguous.
        assert calls[1][:2] == ["place-pairing", "com.kdt.livecontainer.TEAM"]
        assert json.load(open(sess_path))["history"][-1]["bundle_id"] == "com.kdt.livecontainer"

    def test_install_sidestore_pairing_failure_says_install_succeeded(self, sess_path, tmp_path, monkeypatch):
        self._fake_sidestore(monkeypatch, tmp_path, fail_pairing=True)
        self._run(sess_path, "session", "set-account", "a@b.c")
        r = self._run(sess_path, "--json", "install-sidestore", "--udid", "U1")
        assert r.exit_code == 1
        assert "was installed" in r.output and "device place-pairing com.SideStore.SideStore.TEAM" in r.output

    def test_reset_pairing_without_device(self, sess_path):
        r = self._run(sess_path, "--json", "device", "reset-pairing")
        assert r.exit_code == 1
        assert "No device" in r.output
