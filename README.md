# gurk 🥒
[![ci][ci-badge]][ci-link] [![chat][chat-badge]][chat-link] [![ko-fi][ko-fi-badge]][ko-fi-link]

[Signal Messenger] client for terminal.

![screenshot](screenshot.png)

# Installation

## Pre-compiled binary

Download a pre-compiled binary from [Releases].

Or, if you have [`cargo-binstall`](https://github.com/cargo-bins/cargo-binstall):

```shell
cargo binstall --git https://github.com/boxdot/gurk-rs gurk
```

## From source (using `cargo`)

Prerequisites:

* [`protoc`] compiler
* `perl`

```shell
cargo install --git https://github.com/boxdot/gurk-rs gurk
```

## Arch Linux

```shell
pacman -S gurk
```
(as root)
- Official repository, tagged releases: [`gurk`](https://archlinux.org/packages/extra/x86_64/gurk)
```shell
yay -S gurk
```
- AUR source build from Git HEAD: [`gurk-git`](https://aur.archlinux.org/packages/gurk-bin)

## Nix/NixOS

Either per user:

```
$ nix-env --install gurk-rs
```

or system-wide:

```nix
environment.systemPackages = with pkgs; [ gurk-rs ];
```

# Freebsd
#### (as root)
```shell
pkg install net-im/gurk-rs
```
- pkg repositories


```shell
cd /usr/ports/net-im/gurk-rs
make install clean
```
- ports tree
# Usage

Run

```
gurk
```

On the first run, it will open a QR code in your favorite image viewer, such that you can link the
client as a new device. This will also create a configuration file at the default [config
location][config-location]. For the configuration directives, see [`src/config.rs`].

Note: The binary cannot be published on crates.io, because it depends on several official Signal
libraries that are not available on crates.io.

## Finding people

Press **Ctrl-P** to search recent chats and synced contacts by name. Contacts
without messages are marked `[contact]`. Select one and press **Enter** to
open the conversation. To look up someone by exact Signal username instead,
enter `@name.42` (including their digits) and press **Enter**.

For a phone lookup, enter one international number beginning with `+` and the
country code, using digits only after `+` (for example `+12025550123`). Press
**Enter** to request a lookup from Signal. Typing alone does not run a lookup.
**Esc** closes the picker and ignores late replies. Opening a chat does not
send a message. “No discoverable match” can reflect the recipient’s privacy
settings; ask for their Signal username instead.

Gurk refreshes contacts from Signal’s storage service daily while connected
and when another device announces a storage update. `gurk --sync-contacts`
forces a refresh on startup without relinking. Contact refresh does not
import message history. Presage also syncs account settings and groups.

This build pins [Presage #447](https://github.com/whisperfish/presage/pull/447)
by commit. Presage migrates its local `signal.sqlite` on first open. Older
versions may not reopen a migrated profile; use a fresh directory to try it
without upgrading an existing profile.

## Transfer message history (experimental)

Start with `gurk`. When linking for the first time, choose whether to transfer
history. If you opt in, also select Transfer Message History on the phone
after scanning the QR code. Declining starts with empty history. Either way,
use plain `gurk` next time. Existing installations never import automatically.

To transfer again, quit Gurk and run `gurk --link-history`:

- **Update** keeps local-only messages and adds missing ones. Resolve differing
  versions by keeping local, taking incoming, or reviewing them individually
  in your terminal. Deleted local messages stay deleted. Unsafe timestamp
  collisions (different authors) and timed messages are skipped.
- **Replace** discards your active local chat history in favor of the supported
  records on the phone, including losing local-only messages and attachment
  references. It does not delete downloaded files or affect the phone.

The transfer needs a free linked-device slot. Gurk links a temporary device,
checks that both accounts match, and attempts to unlink the temporary device
before the final confirmation. If interrupted, check Linked Devices and remove
only the device marked `(temporary transfer)`. The original link stays in use.

Gurk checks the result before asking for confirmation. Both the changes and
one recovery point are saved together inside the encrypted message database.
Cancelling or failing before commit keeps the previous history and recovery
point. Allow space for the staged import, recovery data and transaction log.

`gurk --rollback` asks before restoring the previous dataset offline. Any
subsequent local changes, including new messages, are lost. Expired messages
are never restored. This does not rewind Signal sessions, contacts on the
phone or files on disk. A successful new Update or Replace supersedes the
recovery point. Use the same data directory for all commands.

The importer handles text and captions, current edit bodies, reactions,
remote deletion markers and available quote references in supported direct,
self and group chats. It skips disappearing and view-once messages, media
files, prior edits and unsupported identities. It does not import read states.
The encrypted download is limited to 512 MiB, expanded records to 2 GiB and
individual frames to 8 MiB. Validation and writes are all-or-nothing.

## Chat

[![chat-qr](chat-qr.png)][chat-link]

# Key bindings

## Default keybindings

* App navigation
  * `f1` Toggle help panel.
  * `ctrl+c` Quit.
* Message input
  * `tab` Send emoji from input line as reaction on selected message.
  * `alt+enter` Switch between multi-line and single-line input modes.
  * `alt+left`, `alt+right` Jump to previous/next word.
  * `ctrl+w / ctrl+backspace / alt+backspace` Delete last word.
  * `ctrl+u` Delete to the start of the line.
  * `enter` *when input box empty in single-line mode* Open URL from selected message.
  * `enter` *otherwise* Send message.
* Multi-line message input
  * `enter` New line
  * `ctrl+j / Up` Previous line
  * `ctrl+k / Down` Next line
* Cursor
  * `alt+f / alt+Right / ctrl+Right` Move forward one word.
  * `alt+b / alt+Left / ctrl+Left` Move backward one word.
  * `ctrl+a / Home` Move cursor to the beginning of the line.
  * `ctrl+e / End` Move cursor the the end of the line.
* Message/channel selection
  * `esc` Reset message selection or close channel selection popup.
  * `alt+Up / alt+k / PgUp` Select previous message.
  * `alt+Down / alt+j / PgDown` Select next message.
  * `ctrl+j / Up` Select previous channel.
  * `ctrl+k / Down` Select next channel.
  * `ctrl+p` Search chats and contacts or enter an exact Signal username or international phone number.
  * `alt+m` Toggle mute for the selected channel (silences notifications; muted channels are marked with `[M]`).
* Clipboard
  * `alt+y` Copy selected message to clipboard.
* Help menu
  * `esc` Close help panel.
  * `ctrl+j / Up / PgUp` Previous line
  * `ctrl+k / Down / PgDown` Next line

## File Uploads
  * `file:///path/to/file` Upload File "file" at path "/path/to/"
  * `file://clip` Upload Content of Clipboard

## Inline Images

Image attachments are shown below their message in terminals supporting a graphics protocol (Kitty,
Ghostty, WezTerm, iTerm2, Sixel), and as colored blocks elsewhere. The maximum height of an image in
lines is configured with `image_height` in `gurk.toml` (default `10`); `image_height = 0` disables
inline images.

## Configuration

### Command-line options

```
-c, --config <PATH>     Path to config file
    --data-dir <PATH>   Path to data directory
    --link-history      Transfer history; Update or Replace existing messages
    --rollback          Restore the previous local history and exit
```

### Environment variables

| Variable | Description |
|----------|-------------|
| `GURK_CONFIG` | Path to config file (same as `--config`) |
| `GURK_DATA_DIR` | Path to data directory (same as `--data-dir`) |
| `XDG_CONFIG_HOME` | Base directory for config files (works on all platforms) |
| `XDG_DATA_HOME` | Base directory for data on all platforms |

### Config file locations

If no config path is specified, `gurk` searches these locations in order:

1. `$XDG_CONFIG_HOME/gurk/gurk.toml` (if `XDG_CONFIG_HOME` is set)
2. `$XDG_CONFIG_HOME/gurk.toml` (if `XDG_CONFIG_HOME` is set)
3. Platform config directory (e.g. `~/Library/Application Support` on macOS, `~/.config` on Linux)
4. `$HOME/.gurk.toml`

### Data directory

The data directory (messages, Signal database and attachments) is determined by:

1. `--data-dir` CLI option or `GURK_DATA_DIR` env var
2. `data_dir` setting in config file
3. `$XDG_DATA_HOME/gurk` (if `XDG_DATA_HOME` is set)
4. Platform data directory (e.g. `~/Library/Application Support/gurk` on macOS)

## Custom keybindings
The default keybindings can be overwritten at startup by configuring
keybindings in `gurk.toml` using the format `keybindings.<mode>.<keycombination> =
"<command>"`. Valid commands are `anywhere`, `normal`, `message_selected`,
`channel_modal`, `multiline`, and `help`. Valid key combination specifiers are e.g. `left,
alt-j, ctrl-f, backspace, pagedown`. The default keybindings can be disabled by
setting `default_keybindings = false`. An empty command removes an existing
binding if it exists in the given mode. Configuration troubleshooted by running
`RUST_LOG=gurk=trace,presage=trace,libsignal=trace gurk --verbose` and examining the resulting `gurk.log`.

### Supported commands
```
help
quit
toggle_channel_modal
toggle_multiline
react
scroll help up|down entry
move_text previous|next character|word|line
select_channel previous|next
select_channel_modal previous|next
select_message previous|next entry
kill_line
kill_whole_line
kill_backward_line
kill_word
copy_message selected
beginning_of_line
end_of_line
delete_character previous|next
edit_message
delete_message
open_url
open_file
toggle_mute_channel
```

### Example configuration
```toml
[user]
display_name = "Your name"

default_keybindings = true

[keybindings.anywhere]
ctrl-c = ""
ctrl-q = "quit"

[keybindings.normal]
ctrl-j = ""
ctrl-k = "kill_line"
ctrl-n = "select_channel next"
ctrl-p = "select_channel previous"
alt-c = "toggle_channel_modal"
up = "select_message previous entry"
down = "select_message next entry"

[keybindings.channel_modal]
ctrl-j = ""
ctrl-k = ""
ctrl-n = "select_channel_modal next"
ctrl-p = "select_channel_modal previous"

[keybindings.message_selected]
alt-y = ""
alt-w = "copy_message selected"
ctrl-t = "react :thumbsup:"
ctrl-h = "react ❤️"
```

## License

 * GNU Affero General Public License v3 only ([AGPL-3.0-only](LICENSE-AGPL-3.0) or
   https://www.gnu.org/licenses/agpl-3.0.en.html)

### Contribution

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in this document by you, as defined in the AGPL-3.0-only license,
shall be licensed as above, without any additional terms or conditions.

[Signal Messenger]: https://signal.org
[`presage`]: https://github.com/whisperfish/presage
[`src/config.rs`]: https://github.com/boxdot/gurk-rs/blob/main/src/config.rs
[chat-badge]: https://img.shields.io/badge/chat-on%20signal-brightgreen?logo=signal
[ci-badge]: https://github.com/boxdot/gurk-rs/actions/workflows/ci.yaml/badge.svg
[ci-link]: https://github.com/boxdot/gurk-rs/actions/workflows/ci.yaml
[chat-link]: https://signal.group/#CjQKILaqQTWUZks14mPRSn0m0zyU9A-buNMG6haQBmWrxJHeEhCc7HLIwCFZRNDw63MWj-fA
[config-location]: https://docs.rs/dirs/3.0.2/dirs/fn.config_dir.html
[Releases]: https://github.com/boxdot/gurk-rs/releases
[`protoc`]: https://github.com/protocolbuffers/protobuf?tab=readme-ov-file#protobuf-compiler-installation
[ko-fi-badge]: https://img.shields.io/badge/Ko--fi-F16061?logo=ko-fi&logoColor=white
[ko-fi-link]: https://ko-fi.com/boxdot
