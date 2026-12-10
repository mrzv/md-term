# md-term

Graphical Markdown viewer for Kitty, Ghostty, and WezTerm. Its Tokyo Night Moon chrome, conditional tab bar, status line, and centered pickers follow `pdfterm` and `office-term`. The executable is `mdterm`.

Pandoc parses Markdown; Typst lays out one continuous, auto-height vector canvas. Bounded horizontal strips around the viewport are rasterized for the Kitty graphics protocol—there are no page breaks or page navigation. Headings, tables, lists, code, local images, and inline/display TeX math render as a document rather than terminal text.

## Install

Requires Rust 1.88+, Pandoc with a Typst writer, and Typst on `PATH`. Development was exercised with Pandoc 3.13 and Typst 0.15.1.

```sh
# macOS
brew install pandoc typst
cargo install --path .
```

On Linux, install Pandoc and Typst using their upstream distributions or your package manager, then run the same Cargo command. A Kitty-graphics-capable terminal is required for interactive viewing. Run outside tmux; tmux is rejected explicitly.

Typst uses installed fonts and its bundled Latin/math fonts. Install a CJK font such as Noto Serif CJK SC for Chinese/Japanese text on Linux; macOS also uses Hiragino Mincho ProN when available. Other scripts require fonts covering their characters.

## Usage

```sh
mdterm README.md
mdterm first.md second.md       # separate tabs
mdterm                         # browse current directory
cat README.md | mdterm          # read piped Markdown
mdterm - < README.md            # explicitly select stdin
mdterm notes.md - < README.md   # mix file and stdin tabs
mdterm --light book.md
mdterm --ppi 120 book.md
mdterm --config colors.toml book.md
mdterm --export document.png README.md
cat README.md | mdterm --export stdin.png
```

With no file arguments, piped stdin is read through EOF. Use `-` to select stdin explicitly, at most once. Keyboard controls still use the controlling terminal. Stdin opens as a private snapshot named `stdin`; relative images and Markdown links resolve from the working directory.

`--export` renders the entire continuous document without a terminal and refuses to overwrite an existing file. It requires exactly one input and allocates a full-document bitmap, unlike interactive viewing. `--ppi` accepts 36–576 (default 240, or 250% zoom; 96 PPI is 100%). Dark rendering is the default.

## Controls

| Key | Action |
| --- | --- |
| `j` / `k`, arrows, mouse wheel | Smooth vertical scrolling |
| `h` / `l`, left/right | Pan horizontally |
| Space / PageDown; Backspace / PageUp | Scroll 85% of the viewport forward/backward |
| `S` | Toggle smooth scrolling (enabled by default) |
| `p` | Toggle detailed background render / encode / upload / output profiling |
| `g` / `G`, Home / End | Document top / bottom |
| `:` | Jump to a percentage (0–100) |
| `/` | Search rendered text blocks, case-insensitively |
| `n` / `N` | Next / previous matching text block |
| `t` | Heading outline |
| Enter / `L` | Browse document links |
| Left click | Follow a rendered document link |
| `b` / `B` | Back / forward navigation history |
| `+` / `-` / `0` | Zoom in / out / reset to startup resolution |
| `m` | Toggle fit-width / original resolution |
| `i` | Toggle dark/light rendering |
| `r` / `R` | Reload the active document |
| `f` | Browse for another document in a new tab |
| `o` | Enter a file path to open in a new tab |
| Tab / Shift-Tab; Alt-1…9 | Switch tabs |
| `?` | Help |
| `q` | Close a pane or the active tab; exit after the last tab |
| Esc | Close a pane, clear an active search, otherwise exit |
| Ctrl-C | Exit |

In lists, `j`/`k` or arrows select, Enter activates, and `/` starts a case-insensitive filter. `o` enters a file path. Hidden files/directories are omitted from the browser; paths can still be opened explicitly. The browser recognizes `.md`, `.markdown`, `.mdown`, `.mkd`, and `.mdx` (MDX is treated as Markdown, not executed).

The active file is checked for changes every 750 ms. Stdin is not watched; manual reloads and theme changes reuse its captured contents. Failed reloads retain the previous rendering; edit again or press `r` to retry. A successful reload closes an open outline to discard stale heading selections. Theme changes and reloads re-typeset synchronously; zoom resamples the cached vector canvas without rerunning Pandoc or Typst. Inactive file tabs reload when activated.

Smooth scrolling follows `pdfterm`'s 16 ms eased steps, with immediate reversal and no queued animation backlog. Jumps, search, tab changes, and modal panes cancel unfinished movement. A single background worker rasterizes and encodes reusable strips, targeting 256 logical rows and 1,048,576 pixels per image. Cell-sized raster bleed and transparent edge padding let adjacent strips occupy exclusive whole-cell rectangles without scaling or overlap, including through Herdr. Scroll positions remain pixel-exact. Each image stays within the 4,194,304-pixel transport limit (16 MiB decoded RGBA).

The bounded cache normally keeps the visible area, two viewports ahead, and one behind; crossing a strip boundary reuses existing images instead of rebuilding the viewport. Uploads are interleaved with input outside synchronized drawing. Cold jumps retain the previous complete view until the replacement is ready; obsolete queued work is discarded.

The status line shows main-thread frame work and a `cache` indicator when the visible strips are ready. Press `p` for the latest background strip's SVG rendering and PNG/base64 encoding times, plus main-thread upload and terminal-output/flush timings. Background work is not charged to frame time. These measurements describe application work, not terminal-emulator display latency.

## Math

Use `$E = mc^2$` for inline math and `$$...$$` on separate lines for display math. Fractions, Greek letters, integrals, matrices, and other supported TeX expressions are converted by Pandoc to Typst math. This is not a full LaTeX engine: custom packages/macros and unsupported commands follow Pandoc's conversion limitations.

## Code blocks

Add a language tag to fenced code blocks to enable syntax highlighting:

```rust
fn main() {
    println!("Hello, world!");
}
```

Highlighting uses Typst's bundled language definitions and follows the dark/light theme (`i`). Untagged blocks and unsupported languages remain plain monospaced text. Code remains searchable as its original text. Highlighting happens during layout, not scrolling or zoom.

## Markup colors

Inline code, bold, italics, headings, links, block quotes, and strikethrough use colors matched to the document's dark/light theme. Formatting and search remain unchanged; coloring happens during layout.

On startup, mdterm creates `$XDG_CONFIG_HOME/mdterm/config.toml`, or `~/.config/mdterm/config.toml` when `XDG_CONFIG_HOME` is unset. The generated file contains both complete palettes. Use `--config colors.toml` to read a different existing file instead. Configuration is read at startup; restart mdterm after editing it.

For example, a partial configuration can override just these colors:

```toml
[markup]
enabled = true

[markup.dark]
inline_code = "#c3e88d"
strong = "#ff966c"
emphasis = "inherit"

[markup.light]
inline_code = "#0a3069"
strong = "#cf222e"
```

Both `[markup.dark]` and `[markup.light]` accept `inline_code`, `strong`, `emphasis`, `heading`, `link`, `quote`, and `strike`. Missing entries use that theme's defaults. Values are `"#RRGGBB"` or `"inherit"` to keep the surrounding text color, including inside another styled element.

Set `[markup] enabled = false` to disable markup colors while preserving bold, italic, monospaced, and other formatting. Code-block syntax highlighting is independent and remains enabled.

## Rendering boundaries

- Search, outline, and heading-fragment navigation jump to text-block coordinates; matches are not highlighted.
- Zoom changes raster resolution, not document layout. Keyboard zoom and fit-width share the 36–576 PPI range (up to 600%).
- Local images are copied into a private rendering directory. Relative paths use the source file's directory, or the working directory for stdin. Remote/data images are not fetched and become descriptive text.
- Markdown image syntax and standalone HTML `<img>` tags are supported, including an image alone inside `<p align="center">`. HTML images use `src`, `alt`, and a positive integer `width` in pixels; other image attributes are ignored.
- SVG images can use installed fonts and embedded raster images. External image references inside an SVG are not loaded.
- Local Markdown links (including heading fragments) open in new tabs. Heading fragments within the current document stay in that tab. HTTP(S)/mailto links use the system opener only when clicked or explicitly selected from the link list. Other schemes and non-Markdown file links are rejected.
- Source metadata, raw HTML, and styling attributes are not used as executable layout instructions. Code-fence language tags reach the highlighter only as quoted text; other code attributes are discarded. Raw Typst/TeX blocks are displayed as inert code. Unsupported math follows Pandoc's conversion behavior.
- Private rendering files are removed after layout; the cached vector document stays in memory. A stdin snapshot is removed when its tab closes and pending rendering releases it. Exported PNGs are retained.
- Terminal pixel dimensions come from the terminal window size; when unavailable, the viewer assumes 8×16-pixel cells.
- Drawable terminal heights and cell widths above 10,000 pixels, or individual cells above 4,194,304 pixels, exceed the graphics transport limits and are rejected.
