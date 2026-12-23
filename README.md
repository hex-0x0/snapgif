<h1 align="center">
  <img alt="snapgif" src="data/icons/io.github.hex_0x0.Snapgif.svg" width="160" height="160"/>
  <br>
  snapgif
</h1>

<p align="center">
  <strong>Capture your screen as a GIF, as easily as taking a screenshot</strong>
</p>

snapgif is a small screen recorder for Linux focused on quick, compact GIFs.
Pick a monitor, window or area, hit record, and get a GIF ready to paste.

## Features

* 🎞️ High-quality, small GIFs encoded with [gifski](https://gif.ski)
* ✂️ Edit a GIF before or after saving it: cut frames, crop, resize, add text, reverse, boomerang, change the speed
* ⚖️ See the estimated file size before saving, or set a maximum
* 🖼️ Save as animated WebP, or save a single frame as PNG
* 🔁 Trim videos and convert them to GIF, one or several at once, also by drag and drop
* 📋 Copy the result to the clipboard automatically or from the notification
* 📐 Pick an exact size or shape for the area, or record the last area again (Ctrl+L or `--record-last-area`)
* 🗂️ History of all recordings, with previews, renaming and trashing several at once
* 🖥️ Record a monitor, a window, or a selected area (with a live size readout)
* ⏱️ Auto-stop after a set time, with the window hidden while recording
* 📌 Optional top bar / tray icon for one-click recording
* ⌨️ A global shortcut command you can bind in your desktop settings
* 📼 Also records WebM, MP4 and Matroska video, with desktop audio and microphone

## Top bar icon on GNOME

GNOME has no system tray by default. To use “Show in Top Bar”, install the
AppIndicator extension, e.g. on Debian/Ubuntu:

```shell
sudo apt install gnome-shell-extension-appindicator
gnome-extensions enable ubuntu-appindicators@ubuntu.com
```

Then log out and back in.

## Experimental features

Run with `SNAPGIF_EXPERIMENTAL=all` (or a comma-separated list of
`experimental-formats`, `multiple-video-sources`, `window-recording`) to enable
features that may be unstable.

## Runtime requirements

* pipewire and gstreamer-plugin-pipewire
* xdg-desktop-portal with a backend (gnome, gtk, kde, wlr, …)

## Building

With Flatpak (recommended):

```shell
flatpak-builder --user --install --force-clean build-dir build-aux/io.github.hex_0x0.Snapgif.json
flatpak run io.github.hex_0x0.Snapgif
```

For development, use `build-aux/io.github.hex_0x0.Snapgif.Devel.json`. It is a
separate app (`io.github.hex_0x0.Snapgif.Devel`) with its own settings, debug
logs and experimental formats.

With Meson (needs meson, ninja, cargo, gtk4, libadwaita, gstreamer and
gstreamer-plugins-base):

```shell
meson setup _build --prefix=/usr/local
ninja -C _build install
```

## Credits

snapgif is based on [Kooha](https://github.com/SeaDve/Kooha) by Dave Patrick
Caberto and its contributors and translators. Thank you for the excellent
foundation.

GIF encoding uses [gifski](https://gif.ski) by Kornel Lesiński.

## License

snapgif is licensed under the GNU Affero General Public License, version 3 or
later (see [COPYING](COPYING)). Kooha is licensed under the GNU GPL v3 or later;
gifski is licensed under the AGPL v3, which the combined work follows.
