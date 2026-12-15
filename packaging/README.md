# Linux overlay

The overlay supports transparency, always-on-top placement, click-through, hover unlock and full-screen detection on X11 and XWayland. A compositor is needed for transparency. The optional tray icon requires an AppIndicator host. On GNOME, enable an AppIndicator extension to use it.

The overlay selects XWayland in a Wayland session when XWayland is available. Set `IVLYRICS_NATIVE_WAYLAND=1` to opt out. Native Wayland can display lyrics, with limited positioning and stacking and without click-through or full-screen detection. The XWayland overlay can detect full-screen X11 and XWayland windows only. Set `WEBKIT_DISABLE_DMABUF_RENDERER=1` to disable WebKitGTK's DMA-BUF renderer when troubleshooting older WebKitGTK setups. On WebKitGTK 2.54 and newer, the port defaults to forcing the shared-memory renderer.

## Build and install

On Arch, install the build tools and runtime dependencies:

```sh
sudo pacman -S --needed base-devel nodejs npm rust pkgconf gtk3 webkit2gtk-4.1 \
  libsoup3 libayatana-appindicator librsvg fontconfig
```

Build the pacman package as a regular user with `npm run package:arch`. Install the resulting `artifacts/*.pkg.tar.zst` with `sudo pacman -U` and launch `ivlyrics-overlay`.

For an AppImage, run `npm ci` and `npm run build:linux`. Make the AppImage in `artifacts/` executable and launch it. If FUSE 2 is unavailable, launch it with `--appimage-extract-and-run`.

## Connect ivLyrics

Start the overlay, then enable **Desktop Overlay** under **Settings → General** in ivLyrics inside Spotify. Both apps use port `15000` by default. Confirm the local listener with `curl http://127.0.0.1:15000/status`.

The official release feed has no Linux assets. Update by rebuilding from a newer source checkout and replacing the installed package or AppImage.
