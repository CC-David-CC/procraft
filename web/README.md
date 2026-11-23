# ProCraft in WebOS

Build with Rust 1.99.1, the `wasm32-unknown-unknown` target, and
wasm-bindgen CLI 0.2.129.

```sh
scripts/build-web.sh /absolute/path/to/procraft-site
```

Serve the static output from a secure context with WebGPU. The WebOS bundle
places the output in `native/` and uses `web/mount.mjs` with Desktop's Binary
Studio host and stylesheet.

Use **Open**, **Import**, **Save**, and **Save as** in the WebOS window. Save
writes the editor's layered `.procraft` package. Each gallery artwork has its
own Files path and last confirmed revision. To preserve both copies of a
conflicting revision, choose a new path with **Save as**. ProCraft can open
native packages and supported source images, and **Import** inserts a raster
layer into the current artwork. Artwork exports use the browser download
folder. Downloaded files and gallery artwork have separate save behavior.

The gallery is kept in the browser window's memory. To keep an artwork across
windows or restarts, save it to Files. The browser port uses its own brushes
and fonts. Time-lapse recording, FFmpeg video import and MP4 export use the
native desktop app.

The browser port starts with the MIT or Apache 2.0 patch in
[OpenPlayground](https://github.com/daijro/openplayground/tree/4317d6b7ec991926713fd1af1bc715c42c0e8a55/patches/procreate).
The editor and its asset notices are in `LICENSE-MIT`, `LICENSE-APACHE`,
`NOTICE` and `ATTRIBUTION.md`.
