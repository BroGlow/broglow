<a href="../../">Back to the project</a>

<a name="install"></a>

# Install and connect

No lamp yet? Install and configure BroGlow now.
The app and terminal dashboard show your local agent sessions and their status
without any hardware. Install below and [connect your coding agents](agents.md);
pairing and lamp controls can wait until you have a device.

<a name="homebrew"></a>

## Install with Homebrew

```bash
brew install broglow/tap/broglow
broglow install
```

The required `broglow install` step installs the menu-bar app and starts it at
login. It sets up only the agents it detects, adding hooks for Claude Code,
Codex, GitHub Copilot CLI and [FreeHand](agents.md#freehand-setup) (macOS and Linux),
plus a plugin for opencode. In Codex,
[review the hooks](agents.md#codex-setup). [T3 Code](agents.md#t3-code-setup)
works automatically without hooks. No Homebrew, or on Windows or Linux?
See [Alternative installations](alternatives.md).

On macOS and Linux, the login service keeps the `BROGLOW_HOME` and `T3CODE_HOME`
values you set when running `broglow install`. Relative paths start in the directory
where you ran the command. Repeat installation after changing either location.
On macOS, the Dashboard button opens the same BroGlow and T3 data directories as the tray.

If Homebrew asks you to trust a formula, review it first. The
[tap guide](https://github.com/BroGlow/homebrew-tap) explains how to
limit trust to BroGlow.

To update later, open Settings in the menu-bar app: it shows your version and, after
a quiet check (once at startup, or on **Check for updates**), whether a newer release
exists. **Update via Homebrew** runs `brew update && brew upgrade broglow && broglow install`
and restarts the app. You can also run those commands in a terminal. If the upgrade
fails, Settings shows the error and offers **Retry update**. Homebrew and installer
output goes to `~/.broglow/update.log` (or `$BROGLOW_HOME/update.log`). Each retry
replaces that log.

The startup check makes one request to GitHub without sending personal information.
You can turn it off in Settings.

**Specific releases.** Homebrew keeps versioned formulas off your default
`PATH`. To use one, run its executable directly. The following example sets
up version 1.5.2 for the same menu-bar app and hooks.

```bash
brew install broglow/tap/broglow@1.5.2
"$(brew --prefix broglow@1.5.2)/bin/broglow" install
```

<a name="open"></a>

## Open BroGlow

To open the Mac app, press **⌘ Space**, search **BroGlow** and press Return. Its
traffic-light icon in the menu bar opens the session controls.
In Terminal, `broglow` opens the dashboard.

![The BroGlow menu-bar popover: three live sessions, one working and two paused, with Dashboard, Settings and Lamps controls]({{ repo_url }}/raw/HEAD/site/assets/photos/popover-dark.png)

<a name="colors"></a>

## What the colors mean

BroGlow shows your local session status: **green** while an agent is
working, **yellow** when a session has finished its turn and waits for you, **red**
when an agent asks a question or needs a permission. The popover marks each session
with these colors even without a lamp. A connected lamp mirrors their combined
status; **Settings → Mixed sessions** decides between green and yellow when
sessions disagree.

![Green: an agent is working]({{ repo_url }}/raw/HEAD/site/assets/photos/state-green.jpg)
![Yellow: a session waits for you]({{ repo_url }}/raw/HEAD/site/assets/photos/state-yellow.jpg)
![Red: an agent needs your answer]({{ repo_url }}/raw/HEAD/site/assets/photos/state-red.jpg)

<a name="pairing"></a>

## Pair once, then place it on your desk

Connect one flashed lamp with a USB data cable. On macOS, BroGlow starts setup
automatically within five seconds. Allow Bluetooth and approve any macOS pairing prompt.
To retry, click the **Lamp** button in the menu footer (it reads **Lamps** once you have
several) and choose **Add lamp**. Add lamps one at a time; existing lamps stay saved.

The Terminal alternative is:

```sh
broglow ble pair
broglow ble status
```

Wait for **Connected** on the intended lamp's row: **Lamp added** only means saved.
Connected confirms a status write, not visible LED operation. Then power the lamp from
your Mac or a USB adapter. BroGlow reconnects automatically when the lamp is in range,
as long as the app is running and lamp control and Bluetooth are on.
If several boards are connected at once or setup fails, see [USB-assisted setup](hardware.md#usb-assisted-setup).

<a name="controls"></a>

## Adjust brightness and manage lamps

Open the **Lamp** button in the menu footer and expand a lamp's row:

- **Name:** up to 40 characters, saved on this Mac; blank restores the automatic label.
- **Identify:** lights the connected lamp's red, yellow and green LEDs in turn a few
  times, then returns to the current status.
- **Light brightness:** 0–100% for that lamp. **All lamps** replaces every saved lamp's
  individual level. Preview ends two seconds after the last change. At 0%, the
  controlled LEDs stay dark (the board's red power LED stays on), but Bluetooth stays
  connected and **Identify** still works. Changes made while a lamp is offline apply
  when it reconnects; they do not turn lamp control back on.
- **Forget lamp:** removes it, with its name and brightness, from this Mac; the Bluetooth
  bond remains. Forgetting the last lamp also turns lamp control off.

On macOS, unplugging a forgotten lamp's USB cable for at least five seconds and
reconnecting it adds the lamp again; turn off **Settings → Lamps → Automatically add
forgotten lamps over USB** (on by default) if you connect lamps only for power.
Restarting the app does not add a forgotten lamp again; **Add lamp** with a USB data
cable always works. Saved disabled lamps stay disabled.

The terminal dashboard is optional: show its shortcut under
**Settings → Appearance → Show Dashboard button**, or run `broglow dashboard-button show`.

Updating the app does not flash the board: see [flashing and recovery](hardware.md#flash-and-recover-usb-upload).
