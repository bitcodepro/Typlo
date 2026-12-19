# Typlo

Typlo is a desktop utility for fixing text typed in the wrong keyboard layout, checking spelling, and reusing clipboard items and snippets. On Windows and macOS it also captures and edits screenshots.

## Install

Download Typlo from [GitHub Releases](https://github.com/bitcodepro/Typlo/releases).

- **Windows x64:** Run the installer, or extract the portable ZIP and open `Typlo.exe`.
- **macOS Apple Silicon:** Extract the Mac archive, drag `Typlo.app` into Applications, and open it. In System Settings, allow Accessibility (also called Device Control and Data Access) and Input Monitoring for Typlo. For screenshot capture, allow Screen & System Audio Recording when macOS prompts. Use the keyboard icon in the menu bar to open Settings.

## Default shortcuts

| Shortcut | Action |
|---|---|
| Ctrl + Shift | Switch keyboard layouts |
| Ctrl + Alt + Shift + Space | Convert selected or recently typed text |
| Ctrl + Alt + Shift + Z | Undo the last confirmed conversion |
| Ctrl + Shift + L | Fix spelling in selected text |
| Ctrl + Shift + V | Open clipboard history |
| Ctrl + Alt + Shift + S (Windows) · Ctrl + Shift + [ (macOS) | Open snippets |
| Win + Shift + S (Windows) · Fn + Shift + S (macOS) | Copy a screenshot of an area |
| Ctrl + Shift + " (Windows) · Ctrl + Shift + ] (macOS) | Open clipboard images in the image editor |

Open **Settings** from the Typlo tray or menu-bar icon to customize shortcuts and layout rules.

## Share on a local network (Windows)

1. Open **Settings → Computers** on both PCs. Show a pairing code on one and enter it on the other within two minutes. If discovery is blocked, enter the other PC’s private IPv4 address. If only one PC saved the pairing, select **New code for the same computer** on that PC and enter it on the other.
2. Click **Connect** on both PCs. Use **Check connection** to verify the other PC is ready.
3. Send a message from **Computers** or press **Ctrl + Shift + V** and select **↗** beside a text, image or file. The recipient finds it in Typlo history. Files are saved in **Received files**.

**Disconnect** stops sharing and keeps the pairing. Typlo starts offline every time. Only selected items are sent. For private network firewalls, pairing uses UDP 49238 and sharing uses TCP and UDP 49237.
