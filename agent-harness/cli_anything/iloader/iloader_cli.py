"""cli-anything-iloader: agent-friendly CLI for the iloader sideloader."""

import json
import os
import shlex
import sys
import tempfile

import click

from cli_anything.iloader.core import ipa as ipa_mod
from cli_anything.iloader.core.session import ANISETTE_SERVERS, Session
from cli_anything.iloader.utils import iloader_backend as backend

__version__ = "1.0.0"

# Bundle id isideload treats as AltStore (`SpecialApp::AltStore`), the one app it embeds the
# pairing file into.
ALTSTORE_BUNDLE_ID = "com.rileytestut.AltStore"

_session: Session | None = None
_repl_mode = False


def get_session() -> Session:
    global _session
    if _session is None:
        _session = Session()
    return _session


def emit(ctx, data, human=None):
    """Print data as JSON (--json) or via the human formatter."""
    if ctx.obj["json"]:
        click.echo(json.dumps(data, indent=2, default=str))
    elif human:
        click.echo(human(data) if callable(human) else human)
    else:
        click.echo(json.dumps(data, indent=2, default=str))


def fail(ctx, message: str, code: int = 1):
    if ctx.obj["json"]:
        click.echo(json.dumps({"error": message}))
    else:
        click.echo(f"Error: {message}", err=True)
    if _repl_mode:
        raise click.exceptions.Exit(code)
    sys.exit(code)


def guarded(fn):
    """Convert backend/validation failures into clean CLI errors."""
    import functools

    @functools.wraps(fn)
    @click.pass_context
    def wrapper(ctx, *args, **kwargs):
        try:
            return ctx.invoke(fn, *args, **kwargs)
        except (backend.BackendError, ValueError, OSError) as e:
            fail(ctx, str(e))

    return wrapper


@click.group(invoke_without_command=True)
@click.option("--json", "use_json", is_flag=True, help="Output as JSON")
@click.option("--session", "session_path", default=None, help="Session file path")
@click.option("--dry-run", "dry_run", is_flag=True, help="Do not save session changes")
@click.version_option(__version__)
@click.pass_context
def cli(ctx, use_json, session_path, dry_run):
    """Sideload IPAs to iOS devices with iloader's isideload/idevice engine."""
    global _session
    if session_path:
        _session = Session(session_path)
    ctx.obj = {"json": use_json, "dry_run": dry_run}
    if ctx.invoked_subcommand is None:
        ctx.invoke(repl)


@cli.result_callback()
def auto_save_on_exit(result, use_json, session_path, dry_run, **kwargs):
    if _repl_mode or dry_run:
        return
    sess = get_session()
    if sess.modified:
        try:
            sess.save()
        except OSError as e:
            click.echo(f"Warning: auto-save failed: {e}", err=True)


# ---- session ---------------------------------------------------------------
@cli.group()
def session():
    """Session state: account, anisette server, selected device."""


@session.command("status")
@guarded
@click.pass_context
def session_status(ctx):
    """Show current session state."""
    emit(ctx, get_session().status())


@session.command("set-account")
@click.argument("email")
@click.option("--anisette", default=None, help=f"Anisette server (known: {', '.join(ANISETTE_SERVERS)})")
@click.option(
    "--use-saved-login",
    "saved_login",
    is_flag=True,
    help="Read the password from the iloader GUI's keyring entry instead of ILOADER_PASSWORD",
)
@guarded
@click.pass_context
def set_account(ctx, email, anisette, saved_login):
    """Set the Apple ID (password from ILOADER_PASSWORD or the GUI keyring; never stored)."""
    sess = get_session()
    changes = {"email": email.lower(), "saved_login": saved_login}
    if anisette:
        changes["anisette"] = anisette
    sess.mutate(**changes)
    emit(ctx, sess.status())


@session.command("select-device")
@click.argument("udid")
@guarded
@click.pass_context
def select_device(ctx, udid):
    """Select the target device by UDID (see `device list`)."""
    sess = get_session()
    sess.mutate(device=udid)
    emit(ctx, sess.status())


@session.command("undo")
@guarded
@click.pass_context
def session_undo(ctx):
    """Undo the last session change."""
    emit(ctx, {"undone": get_session().undo()})


@session.command("redo")
@guarded
@click.pass_context
def session_redo(ctx):
    """Redo the last undone session change."""
    emit(ctx, {"redone": get_session().redo()})


@session.command("anisette-servers")
@guarded
@click.pass_context
def anisette_servers(ctx):
    """List known anisette servers."""
    emit(ctx, ANISETTE_SERVERS)


@session.command("reset-anisette")
@guarded
@click.pass_context
def reset_anisette(ctx):
    """Forget the CLI's anisette identity (not the GUI's); the next login provisions a new one."""
    emit(ctx, backend.run_helper(["reset-anisette"]))


# ---- device ----------------------------------------------------------------
@cli.group()
def device():
    """Connected iOS devices (via usbmuxd)."""


def _device_udid(udid):
    target = udid or get_session().state["device"]
    if not target:
        raise ValueError("No device: pass --udid or run `session select-device`")
    return target


def _pairing_helper(args):
    """Run a helper command that builds the pairing file.

    The first RemotePairing on iOS 17.4+ waits for the user to tap Trust on the device,
    so this says so up front and allows as long as `install` does.
    """
    click.echo("If the device asks, unlock it and tap Trust, then enter the passcode.", err=True)
    return backend.run_helper(args, timeout=900)


@device.command("list")
@guarded
@click.pass_context
def device_list(ctx):
    """List devices reported by usbmuxd (rppairingCached: a RemotePairing record is cached)."""
    emit(ctx, backend.run_helper(["devices"]))


@device.command("export-pairing")
@click.argument("output", default="pairingFile.plist", type=click.Path(dir_okay=False))
@click.option("--udid", default=None, help="Target device (default: session device)")
@click.option("--force", is_flag=True, help="Overwrite an existing file")
@guarded
@click.pass_context
def device_export_pairing(ctx, output, udid, force):
    """Export the device pairing file (grants access to the device; keep it private)."""
    target = _device_udid(udid)
    output = os.path.abspath(output)
    if os.path.exists(output) and not force:
        raise ValueError(f"{output} exists; pass --force to overwrite")
    # The helper re-checks atomically, after the device may have waited for Trust.
    emit(ctx, _pairing_helper(["export-pairing", output, "--udid", target] + (["--force"] if force else [])))


@device.command("pairing-apps")
@click.option("--udid", default=None, help="Target device (default: session device)")
@guarded
@click.pass_context
def device_pairing_apps(ctx, udid):
    """List installed apps that take a pairing file (SideStore, StikDebug, ...)."""
    emit(ctx, backend.run_helper(["pairing-apps", "--udid", _device_udid(udid)]))


@device.command("place-pairing")
@click.argument("app")
@click.option("--udid", default=None, help="Target device (default: session device)")
@guarded
@click.pass_context
def device_place_pairing(ctx, app, udid):
    """Write the pairing file into APP (name or bundle id from `device pairing-apps`)."""
    emit(ctx, _pairing_helper(["place-pairing", app, "--udid", _device_udid(udid)]))


@device.command("reset-pairing")
@click.option("--udid", default=None, help="Target device (default: session device)")
@guarded
@click.pass_context
def device_reset_pairing(ctx, udid):
    """Forget the cached RemotePairing record; the next export pairs again under a new host name."""
    emit(ctx, backend.run_helper(["reset-pairing", "--udid", _device_udid(udid)]))


# ---- ipa -------------------------------------------------------------------
@cli.group()
def ipa():
    """Inspect and fetch IPA files."""


@ipa.command("info")
@click.argument("path", type=click.Path())
@guarded
@click.pass_context
def ipa_info(ctx, path):
    """Show bundle id, version and extensions of an IPA."""
    emit(ctx, ipa_mod.inspect_ipa(path))


@ipa.command("fetch-sidestore")
@click.option("--dest", default=".", type=click.Path(), help="Download directory")
@click.option("--flavor", type=click.Choice(["sidestore", "livecontainer"]), default="sidestore")
@click.option("--nightly", is_flag=True)
@click.option("--max-bytes", type=int, default=None, hidden=True, help="Truncate (testing only)")
@guarded
@click.pass_context
def fetch_sidestore(ctx, dest, flavor, nightly, max_bytes):
    """Download SideStore / LiveContainer+SideStore (same sources as iloader)."""
    emit(ctx, ipa_mod.download_sidestore(dest, flavor, nightly, max_bytes))


# ---- account ---------------------------------------------------------------
@cli.group()
def account():
    """Developer account resources (needs ILOADER_PASSWORD; 2FA via ILOADER_2FA_CODE)."""


def _acct_args():
    st = get_session().state
    return backend.account_args(st["email"], st["anisette"], st.get("saved_login", False))


@account.command("certs")
@guarded
@click.pass_context
def account_certs(ctx):
    """List development certificates."""
    emit(ctx, backend.run_helper(["certs"] + _acct_args()))


@account.command("revoke-cert")
@click.argument("serial")
@click.option("--yes", is_flag=True, help="Confirm the destructive action")
@guarded
@click.pass_context
def account_revoke(ctx, serial, yes):
    """Revoke a development certificate by serial number."""
    if not yes:
        raise ValueError("Refusing to revoke without --yes")
    emit(ctx, backend.run_helper(["revoke-cert", serial] + _acct_args()))


@account.command("app-ids")
@guarded
@click.pass_context
def account_app_ids(ctx):
    """List registered App IDs and remaining quota."""
    emit(ctx, backend.run_helper(["app-ids"] + _acct_args()))


@account.command("delete-app-id")
@click.argument("app_id_id")
@click.option("--yes", is_flag=True, help="Confirm the destructive action")
@guarded
@click.pass_context
def account_delete_app_id(ctx, app_id_id, yes):
    """Delete an App ID."""
    if not yes:
        raise ValueError("Refusing to delete without --yes")
    emit(ctx, backend.run_helper(["delete-app-id", app_id_id] + _acct_args()))


# ---- install ---------------------------------------------------------------
@cli.command("install")
@click.argument("ipa_path", type=click.Path())
@click.option("--udid", default=None, help="Target device (default: session device)")
@guarded
@click.pass_context
def install(ctx, ipa_path, udid):
    """Sign with the Apple ID and install an IPA on the device."""
    info = ipa_mod.inspect_ipa(ipa_path)
    sess = get_session()
    target = _device_udid(udid)
    args = ["install", ipa_path, "--udid", target] + _acct_args()
    # isideload embeds the pairing file only into AltStore; give it the GUI's full one.
    if info["bundle_id"] == ALTSTORE_BUNDLE_ID:
        result = _pairing_helper(args + ["--embed-pairing"])
    else:
        result = backend.run_helper(args, timeout=900)
    sess.record({"ipa": info["path"], "bundle_id": info["bundle_id"], "udid": target})
    emit(ctx, result)


@cli.command("sign")
@click.argument("ipa_path", type=click.Path())
@click.argument("output", required=False, type=click.Path(dir_okay=False))
@click.option("--udid", default=None, help="Register this device on the team first (default: session device)")
@click.option("--force", is_flag=True, help="Overwrite an existing output file")
@guarded
@click.pass_context
def sign(ctx, ipa_path, output, udid, force):
    """Sign an IPA with the Apple ID without installing it (default OUTPUT: <name>-signed.ipa)."""
    info = ipa_mod.inspect_ipa(ipa_path)
    output = os.path.abspath(output or os.path.splitext(ipa_path)[0] + "-signed.ipa")
    if os.path.exists(output) and not force:
        raise ValueError(f"{output} exists; pass --force to overwrite")
    target = udid or get_session().state["device"]
    args = ["sign", info["path"]] + (["--udid", target] if target else []) + _acct_args()
    result = backend.run_helper(args, timeout=900)
    signed = ipa_mod.pack_signed_app(result["signed_app"], info["path"], output)
    emit(ctx, {**signed, "udid": target, "special": result["special"]})


@cli.command("install-sidestore")
@click.option("--nightly", is_flag=True)
@click.option("--live-container", is_flag=True, help="Install LiveContainer+SideStore instead")
@click.option("--udid", default=None, help="Target device (default: session device)")
@guarded
@click.pass_context
def install_sidestore(ctx, nightly, live_container, udid):
    """Download, install and pair SideStore in one step, like the GUI's SideStore button."""
    target = _device_udid(udid)
    flavor = "livecontainer" if live_container else "sidestore"
    acct = _acct_args()
    with tempfile.TemporaryDirectory(prefix="iloader-sidestore-") as tmp:
        download = ipa_mod.download_sidestore(tmp, flavor, nightly)
        info = ipa_mod.inspect_ipa(download["path"])
        result = backend.run_helper(["install", download["path"], "--udid", target] + acct, timeout=900)
    get_session().record({"ipa": download["url"], "bundle_id": info["bundle_id"], "udid": target})
    # The pairing file goes into the app the IPA installs (LiveContainer hosts SideStore inside),
    # named by bundle id: another copy installed with a different Apple ID shares its name.
    app = f"{info['bundle_id']}.{result['teamId']}"
    try:
        pairing = _pairing_helper(["place-pairing", app, "--udid", target])
    except backend.BackendError as e:
        raise backend.BackendError(
            f"{app} was installed, but placing the pairing file failed: {e}. "
            f"Retry with: device place-pairing {app}"
        ) from e
    emit(ctx, {"download": download, "install": result, "pairing": pairing})


def _split_line(line: str, windows: bool = os.name == "nt") -> list[str]:
    r"""Split a REPL line like a shell, keeping backslashes literal on Windows.

    POSIX shlex treats a backslash as an escape, which would turn C:\Users\me into C:Usersme.
    Turning only the escape off keeps POSIX quoting, so --dest="C:\My Dir" still works.
    """
    if not windows:
        return shlex.split(line)
    lexer = shlex.shlex(line, posix=True)
    lexer.whitespace_split = True
    lexer.commenters = ""
    lexer.escape = ""
    return list(lexer)


# ---- repl ------------------------------------------------------------------
@cli.command()
@click.pass_context
def repl(ctx):
    """Interactive REPL (default when no subcommand is given)."""
    global _repl_mode
    from cli_anything.iloader.utils.repl_skin import ReplSkin

    _repl_mode = True
    skin = ReplSkin("iloader", version=__version__)
    skin.print_banner()
    pt = skin.create_prompt_session()
    while True:
        try:
            line = skin.get_input(pt, project_name=get_session().state["email"] or "", modified=get_session().modified)
        except (EOFError, KeyboardInterrupt):
            break
        line = line.strip()
        if line in ("exit", "quit"):
            break
        if line == "save":
            get_session().save()
            skin.success("Saved")
            continue
        if not line:
            continue
        try:
            args = _split_line(line)
        except ValueError as e:  # an unclosed quote; leaving the loop would drop unsaved changes
            skin.error(str(e))
            continue
        try:
            cli.main(args=args, prog_name="iloader", standalone_mode=False, obj=ctx.obj)
        except click.exceptions.Exit:
            pass
        except click.ClickException as e:
            skin.error(e.format_message())
    if get_session().modified:
        get_session().save()
    skin.print_goodbye()


def main():
    cli()


if __name__ == "__main__":
    main()
