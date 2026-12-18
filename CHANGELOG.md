# Changelog

Each release's section is published as the notes of its GitHub Release by
`.github/workflows/release.yml`, which looks for the heading `## [<version>]`
of the pushed tag. Add the section before tagging.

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
