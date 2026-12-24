# Changelog

Each release's section is published as the notes of its GitHub Release by
`.github/workflows/release.yml`, which looks for the heading `## [<version>]`
of the pushed tag. Add the section before tagging.

## [Unreleased]

## [0.1.10] - 2026-12-24

### Fixed

- **Notifications from websites said "Chromium".** They now carry Prism's name and icon, and the desktop's notification settings list them under Prism.
- **Clicking a website's notification did not bring up its page.** When the page asks for its window after the click, Prism now shows its tab and comes to the front, on Wayland too.

## [0.1.9] - 2026-12-23

### Added

- **A page for your passwords.** `prism://passwords` shows saved logins in a list you can search and sort, with one login's details beside it. **Settings → Passwords** keeps the settings and a button that opens it.
- **Prism asks who you are before it shows a password.** Showing, copying, changing or deleting a saved login needs your system password (through Polkit), or your master password where the system cannot ask. One answer lasts two minutes by default, counted from when you gave it; Settings offers every time, 1, 2 or 5 minutes, or until the tab closes. **Lock**, closing the tab and sleep end it at once. Changing the master password and exporting a profile with saved logins ask too.
- **Guessing the master password takes longer.** After five wrong ones in a row Prism accepts no other for 30 seconds, then for one minute, then for five minutes after each further one, and shows the time that is left. The right one starts the count over.
- **Copied passwords leave the clipboard** after 45 seconds, or when Prism closes, unless you copied something else. Clipboard managers that respect the usual hint do not keep them.

### Security

- **Your profile's database is private.** `prism.db` holds your history and encrypted passwords, but other users of the computer could read the file where the home folder let them. Only you can now; Prism corrects existing files when it starts.
- **Keys do not linger in memory.** With a master password, locking your passwords now wipes the vault's key from memory. Prism's own copies of the master password, and the key made from it, are wiped right after use; Chromium and the interface may keep some of what you typed.

### Fixed

- **Saved passwords lost after a keyring change.** With both KWallet and GNOME Keyring installed, either can answer Prism, and the key saved in one was reported missing when the other did. Prism now also asks the other running keyrings, and uses only a key that opens your logins. Setting a master password removes the key from all of them.
- **Settings opening blank.** A `prism://` page in a new tab could ask for its data before the tab counted as showing it, was refused, and stayed empty.

## [0.1.8] - 2026-12-22

### Fixed

- **Sign-in crashes.** Prism disables FedCM in windowless Alloy to prevent a CEF crash on sites such as Reddit and ChatGPT.
- **New Tab shortcuts.** Imported and frequently visited sites can now replace default shortcuts in the first row. Your own pins stay in place.
- **Tab sleep.** Settings → General → Performance now saves the on/off switch and idle timeout (1–1,440 minutes). Changes take effect immediately, and pinned tabs stay awake.
- **Hardware video decoding.** On Intel-primary Linux systems with NVIDIA graphics, Chromium now uses the Intel render node and clears a conflicting NVIDIA driver override in child processes so Intel VA-API can decode video.

## [0.1.7] - 2026-12-21

### Added

- **Certificate authorities.** **Settings → Certificates** lists the authorities you have added, imports `.crt`, `.pem` and `.cer` files (PEM bundles and DER are both checked before anything is stored) and removes them again. They live in the NSS database in `~/.pki/nssdb`, shared with Chrome and Chromium, so a school or company proxy certificate makes its sites verify. Restart Prism for a change to reach open sites.
- **Installing the certificate tool.** Managing certificates needs `certutil`. The `.deb` and `.rpm` packages now depend on it (`libnss3-tools`, `nss-tools`). Where it is missing, for example with the portable tarball, Settings offers an **Install** button that asks for your password through `pkexec` and runs the package manager of Debian, Ubuntu, Fedora, openSUSE or Arch. Without `pkexec`, it names the package to install.
- **A page for refused certificates.** When Chromium refuses a site's certificate, Prism shows what is wrong in plain words, with the certificate's details. Continuing is allowed only for that site and that exact certificate, until Prism closes.

## [0.1.6] - 2026-12-19

### Changed

- **Extensions' uninstall pages are no longer shown.** A page an extension asked to have opened when it is removed is cleared before Prism removes it.
- **Extensions can open tabs.** Now that they can reach Prism (see below), a welcome page that an extension opens when it is added appears as an ordinary Prism tab.

### Fixed

- **Extension pop-ups stuck on “Loading”.** The link extensions use to ask Prism about tabs and windows never worked, so a pop-up that waits for that answer, such as Dark Reader's, never finished loading. Extensions you already have are repaired the next time Prism starts, and keep their settings.
- **A separate Chromium window when removing an extension.** Removing an extension that had asked for an uninstall page opened that page in a window of Chromium's own, outside Prism.

## [0.1.5] - 2026-12-19

### Added

- **Window buttons in the tab bar.** Prism now draws minimise, maximise/restore and close itself, in its own Material style, in place of the window system's title bar. Drag an empty part of the bar to move the window, double-click it to maximise or restore, and resize from the window's edges. With tabs at the side the buttons are in the toolbar, and installed web apps have them in their header. This is on by default; **Settings → Appearance → System title bar** brings the window system's title bar back.

### Changed

- **Full screen glides.** The tab bar, toolbar, bookmarks bar and side panel now slide away and fade when you enter full screen, and come back the same way. The page takes its final size at once instead of being resized on every frame of the animation.

### Fixed

- **F11 pressed twice quickly.** The window could end up in full screen with the toolbar showing, or the other way round, and the next F11 then did the opposite of what it should. Prism now asks the window system for one change at a time and applies your latest wish once it has answered.
- **White flash while navigating with a dark theme.** A page on its way in could paint in the browser's own light colour scheme before the dark one reached it, on reload, Back, Forward, a link or a typed address. The old page now stays on screen until the new one has drawn in the dark scheme, for no longer than a fraction of a second.
- **H.264 and AAC download errors that did not say what was wrong.** When the server is missing the archive and answers with its home page, Prism reported only that the runtime was not the size its manifest says. Errors now name the address and the HTTP status, and say when a web page came back instead of the file. Failures to write, unpack or delete name the path and the system's reason.
- A download error stays on the settings card instead of vanishing with a notification, and is written to the log as well.
- A runtime setting that could not be saved is now reported instead of looking like it worked, and Prism does not start from the runtime if it cannot note that it is trying.

## [0.1.4] - 2026-12-18

### Added

- **Colours that follow your accent.** Picking an accent colour now tints the whole interface, not just the buttons and toggles. The tab strip, toolbar, address bar, bookmarks bar, page background, menus and the `prism://` pages (settings cards, sidebar, dropdowns, outlines) take surfaces, text and outline colours from the same hue, in light and dark, in Material You 3's tones. The tint is kept calm for vivid seeds, and a grey seed gives grey surfaces.

### Changed

- **Full-page screenshots scroll and stitch.** Capturing the whole page now scrolls it one screen at a time, takes a picture at each stop and joins them, so pages that lay out at the window's height, scroll inside a container or load as you scroll are captured in full. Sticky bars appear once, in their place; fixed ones are hidden after the first picture, and everything is put back afterwards. Pages that keep growing stop at a limit.
- **The install-as-app dialog opens at once.** It shows the page's name and icon straight away with a spinner, while the manifest and the icon links are asked for at the same time and a few icon candidates are fetched in parallel, the best one winning. A finished offer is kept for a while, so reopening the dialog is instant. Leaving or closing the page cancels the lookup, anything you typed in the meantime is kept, and **Install** waits until the icon is in.

### Fixed

- **White flash when going Back to a dark page.** A page that came back from the back/forward cache painted once in the browser's own light colour scheme before Prism's dark scheme applied again, and that frame was shown. Prism now sends the colour scheme again when a page is reached by Back or Forward and keeps the frames back for a moment (about 30 ms) until it has taken it. Other navigations are not delayed.

## [0.1.3] - 2026-12-18

### Added

- **Optional H.264 and AAC.** The bundled Chromium cannot play H.264 video or AAC audio. **Settings → General → H.264 and AAC** now offers a Chromium build that can. It is off until you ask: Prism downloads it from one fixed https host, checks its size and SHA-256, refuses a build of another CEF release than its own, unpacks plain files only, and starts from it on the next launch. A runtime has to answer `prism --version` before it is used, a start that does not reach a working Chromium is undone by itself, and **Turn off**, **Remove** and `PRISM_STOCK_CEF=1` put the bundled one back.
- `scripts/pack-cef-runtime.sh` packs a CEF build into the archive and `manifest.json` that the downloader reads.
- Issue templates for bug reports and feature requests.

### Fixed

- **Raw HTML pasted into terminals.** Copying text from a web page could put markup such as `<span class="hljs-string">…` on the Wayland clipboard as plain text. Plain text is now offered under every name programs ask for it by, ahead of the HTML, and is never filled in from another type.
- **Text selection stuck after a drag.** When the mouse button was released while Prism was still playing a drag through the page, Chromium stayed in that drag and selecting text stopped working. The drag now ends on release, and also when the release never arrived. A drag nobody accepted no longer counts as a move, so the dragged text is not taken out of its source.
- **Stale copy of Prism after an upgrade.** With the downloaded runtime, Prism runs from a copy of its own binary. An upgrade that kept the old size and modification time (a version bump from a package that preserves the build time) could leave the old copy in use. The copy is now compared by size, modification and change time and inode, checked for damage, written under a name of its own per process (profiles share the folder), synced before it replaces the old one, and leftovers of a crashed copy are removed.
- Launchers and desktop entries made while running from the runtime's copy name the installed Prism, not the copy.
