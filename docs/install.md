# Install & file association

Show files use the `.s21show` extension. Once associations are
installed, double-clicking a `.s21show` file in your file manager
launches the app and loads the show automatically. From the command
line, `s21_hijack path/to/show.s21show` does the same thing.

The format is JSON internally; legacy `.json` show files still load
without conversion.

---

## Linux

`install-linux.sh`, in the release tarball and the repo, does all of this
system-wide (`sudo ./install-linux.sh`; `uninstall-linux.sh` removes it).

By hand, the repo's `assets/` directory has the two files needed:

- `assets/s21_hijack.desktop` — desktop entry advertising the MIME type.
- `assets/s21_hijack-mime.xml` — MIME-info package mapping `*.s21show` →
  `application/x-s21show`.

Per-user install (no root):

```bash
# Install the binary somewhere on PATH.
cargo install --path . --bin s21_hijack

# The help-bubble translations.
mkdir -p ~/.config/s21_hijack/locales
cp assets/locales/*.json ~/.config/s21_hijack/locales/

# Register the MIME type.
mkdir -p ~/.local/share/mime/packages
cp assets/s21_hijack-mime.xml ~/.local/share/mime/packages/
update-mime-database ~/.local/share/mime

# Register the desktop entry.
mkdir -p ~/.local/share/applications
cp assets/s21_hijack.desktop ~/.local/share/applications/
update-desktop-database ~/.local/share/applications

# Set as the default opener for .s21show files.
xdg-mime default s21_hijack.desktop application/x-s21show
```

For a system-wide install replace `~/.local/share` with
`/usr/share` and use `sudo`. After install, log out and back in (or
restart your file manager) to pick up the new association.

---

## Windows

The simplest path is the release helper, which builds the exe, bundles the
runtime `locales\` tree + docs, and (when Inno Setup is installed) compiles the
installer in one step:

```powershell
scripts\build-windows-release.ps1
```

It writes to `dist\`:

- `s21_hijack-v<version>-windows-x64.zip` — portable: `s21_hijack.exe`,
  `locales\`, README, and both licenses (no Rust toolchain needed to run).
- `s21_hijack-v<version>-windows-x64-setup.exe` — the Inno Setup installer
  (Start-menu / optional desktop shortcut + the `.s21show` association).

Both get a `.sha256` sidecar. The version comes from `Cargo.toml`, so the
artifact names match the GitHub release tag the in-app update check compares
against. Pass `-SkipBuild` to repackage an existing `target\release` binary, or
`-SkipInstaller` for the zip only. The exe icon and version info are embedded at
compile time (see `build.rs`), so Explorer and the `.s21show` association both
show the app icon.

The installer is defined by `packaging\windows\s21_hijack.iss`. To compile it
directly (e.g. from the Inno IDE) instead of via the helper:

```powershell
ISCC /DMyAppVersion=0.1.0 packaging\windows\s21_hijack.iss
```

> **Important:** any Inno script must ship the `locales\` folder *beside*
> `s21_hijack.exe` (the bundled `.iss` does this) — without it every tooltip
> falls back to English (see [Help-bubble translations](#help-bubble-translations)).

The `.s21show` file association lives in `assets/s21_hijack_assoc.iss` as a
standalone `[Registry]` fragment (the full `.iss` `#include`s it, so there's one
source of truth). To add it to a different `.iss` instead:

```iss
; In your .iss file:
#include "path\to\s21_hijack_assoc.iss"
```

Or copy its `[Registry]` section verbatim into your existing
`[Registry]` block. Inno picks `HKLM` vs `HKCU` automatically based on your
`PrivilegesRequired` setting.

For a manual one-off install without an installer, use the
ready-made `.reg` template:

1. Open `assets/s21_hijack_register.reg` in a text editor.
2. Replace `C:\\Path\\To\\s21_hijack.exe` (two locations) with the
   absolute path to your installed binary.
3. Double-click the file in Explorer (or `regedit /s
   s21_hijack_register.reg`). It writes to `HKEY_CURRENT_USER` so
   no admin elevation is required; the association is per-user.

---

## macOS

Each release has a disk image, `s21_hijack-v<version>-macos-universal.dmg`:
open it and drag **S21 HiJack** to Applications. The app is signed and
notarized, runs on Apple Silicon and Intel Macs (macOS 11 or newer), and
registers the `.s21show` association, so double-clicking a show opens it.

To build it yourself (Xcode command line tools, both Rust targets, and a
Developer ID signing certificate):

```bash
rustup target add aarch64-apple-darwin x86_64-apple-darwin
SKIP_NOTARIZE=1 scripts/build-macos-release.sh
```

Without `SKIP_NOTARIZE=1` it is also sent to Apple's notary service; the
script's header lists the credentials that needs. The bundle's `Info.plist`,
with the document type, comes from `packaging/macos/Info.plist.in`.

Without a certificate, `cargo run --release -- path/to/show.s21show` runs the
app from the source tree and opens the show.

---

## CLI usage

The optional positional argument:

```
s21_hijack [SHOW_FILE]
```

When provided, the path is pre-populated in the Setup tab's "Show
file:" field and the show is loaded automatically on the first
frame. Combine with the existing flags for full control:

```
s21_hijack --console-ip 192.168.1.10 --mode mode2 my_gig.s21show
```

The connection flags you give (console IP and port, local port, trigger
port, mode, iPad address and ports, monitor and web port, Go.dot address and
port) win over the settings saved in that show; the rest come from the show.
The Setup tab's status line names them. They hold for that show only, not for
one opened later, and saving the show saves them in it. The allowlists
(`--monitor-allow-cidr`, `--web-allow-cidr`, `--trigger-allow-cidr`) are
different: they hold for every show opened in that run, over the show's own,
and are not saved in it. With `--headless`, the network settings come from the
command line alone (except Go.dot's address).

---

## Help-bubble translations

The interface is English-only by design, but the hover **help bubbles**
(tooltips) can be localised. English is always the reference and is shown
whenever a translation is missing — so a partial translation is fine, and the
app works with no translation files at all.

Translations are plain JSON files, one per language. At startup the app scans
these locations, with later ones overriding earlier (so a machine-specific file
can override a shipped translation):

1. **Shipped with the app** — a `locales/` folder next to the executable, or
   `share/s21_hijack/locales/` under the prefix `install-linux.sh` installed to
   (`/usr/local` by default).
2. **Project tree** — `assets/locales/` (relative to the working directory),
   used when running from source with `cargo run`. The repo ships
   `template.json` (the English reference) and an example `fr.json` here.
3. **User config** — a `locales/` folder beside `preferences.json`, for
   per-machine overrides:
   - **Windows:** `%APPDATA%\s21_hijack\locales\`
   - **Linux:** `~/.config/s21_hijack/locales/`
   - **macOS:** `~/Library/Application Support/s21_hijack/locales/`

Each file is named with a language code (e.g. `fr.json`) and maps help keys to
translated text. Start from the reference template — copy `template.json` (the
full English key list, in `assets/locales/` and shipped with the app) to a
new `<code>.json`, or regenerate it from the app:

```
s21_hijack --dump-help-template > fr.json
```

Then edit `fr.json`: set `"_name"` to the language's display name (shown in the
picker) and translate each value. Leave the keys unchanged — they are the
stable identifiers the app looks up. Any key you omit falls back to English.

```json
{
  "_name": "Français",
  "cue.go": "Rappeler le cue suivant.",
  "cue.undo": "Annuler le dernier rappel de cue / snapshot."
}
```

Drop the file into one of those folders, restart the app, and pick the language
under **Setup → Advanced… → Help bubbles**. Adding or editing a language never
requires rebuilding the app. `en.json` and `template.json` are ignored — they
are references, not selectable languages.

Note: a language renders only if a bundled font covers its script. The bundled
Noto Sans covers Latin, Cyrillic and Greek (Western-European languages render
as-is), and per-language Noto Sans CJK subsets cover **Chinese, Japanese and
Korean** (the app swaps to the matching subset when you pick zh/ja/ko). Other
non-Latin scripts (Arabic, Hebrew, Thai, …) would need a covering font added to
`src/ui/fonts.rs` first. If you edit the zh/ja/ko text, regenerate the CJK
subsets with `python scripts/subset_cjk.py` (needs `fonttools`) so any new
glyphs are embedded.
