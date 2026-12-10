use anyhow::{Context, Result, bail, ensure};
use html5gum::{HtmlString, StartTag, Token, Tokenizer};
use resvg::{tiny_skia, usvg};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use crate::config::{Color, Markup};

#[derive(Clone)]
pub struct RenderOptions {
    pub dark: bool,
    pub ppi: u32,
    pub markup: Arc<Markup>,
}

pub struct Entry {
    pub text: String,
    pub x: f64,
    pub y: f64,
    pub level: Option<u8>,
    pub target: Option<String>,
    pub id: Option<String>,
}

struct LinkRegion {
    left: f64,
    top: f64,
    right: f64,
    bottom: f64,
}

struct Link {
    target: String,
    regions: Vec<LinkRegion>,
}

pub enum Source {
    File(PathBuf),
    Stdin {
        snapshot: tempfile::NamedTempFile,
        directory: PathBuf,
    },
}

impl Source {
    pub fn file(path: &Path) -> Result<Self> {
        let path = fs::canonicalize(path)
            .with_context(|| format!("cannot open Markdown document {}", path.display()))?;
        ensure!(path.is_file(), "not a Markdown file: {}", path.display());
        Ok(Self::File(path))
    }

    pub fn stdin(input: &mut impl io::Read) -> Result<Self> {
        let directory =
            std::env::current_dir().context("cannot determine stdin resource directory")?;
        let mut snapshot = tempfile::Builder::new()
            .prefix("md-term-stdin-")
            .suffix(".md")
            .tempfile()
            .context("cannot create private stdin snapshot")?;
        io::copy(input, snapshot.as_file_mut()).context("cannot read Markdown from stdin")?;
        Ok(Self::Stdin {
            snapshot,
            directory,
        })
    }

    fn path(&self) -> &Path {
        match self {
            Self::File(path) => path,
            Self::Stdin { snapshot, .. } => snapshot.path(),
        }
    }

    pub fn directory(&self) -> &Path {
        match self {
            Self::File(path) => path.parent().unwrap_or(Path::new(".")),
            Self::Stdin { directory, .. } => directory,
        }
    }

    pub fn name(&self) -> &OsStr {
        match self {
            Self::File(path) => path.file_name().unwrap_or_default(),
            Self::Stdin { .. } => OsStr::new("stdin"),
        }
    }
}

pub struct Document {
    pub source: Arc<Source>,
    pub entries: Vec<Entry>,
    links: Vec<Link>,
    tree: usvg::Tree,
}

pub struct Raster {
    pub pixels: tiny_skia::Pixmap,
    pub render_elapsed: Duration,
}

impl Document {
    /// Hit-test a terminal cell expressed in document points.
    pub fn link_at(&self, cell: [f64; 4]) -> Option<&str> {
        let [x, y, width, height] = cell;
        let right = (x + width).min(f64::from(self.tree.size().width()));
        let bottom = (y + height).min(f64::from(self.tree.size().height()));
        if right <= x || bottom <= y {
            return None;
        }
        self.links
            .iter()
            .flat_map(|link| link.regions.iter().map(move |region| (link, region)))
            .filter(|(_, region)| {
                region.left < right && region.right > x && region.top < bottom && region.bottom > y
            })
            .min_by(|(_, a), (_, b)| {
                let distance = |region: &LinkRegion| {
                    (region.left + region.right - x - right).powi(2)
                        + (region.top + region.bottom - y - bottom).powi(2)
                };
                distance(a).total_cmp(&distance(b))
            })
            .map(|(link, _)| link.target.as_str())
    }

    pub fn dimensions(&self, ppi: u32) -> (u32, u32) {
        let scale = f64::from(ppi) / 72.0;
        (
            (f64::from(self.tree.size().width()) * scale).ceil() as u32,
            (f64::from(self.tree.size().height()) * scale).ceil() as u32,
        )
    }

    pub fn rasterize(&self, ppi: u32, x: u32, y: u32, width: u32, height: u32) -> Result<Raster> {
        ensure!(ppi > 0, "render resolution must be greater than zero");
        let (canvas_width, canvas_height) = self.dimensions(ppi);
        ensure!(
            width > 0 && height > 0 && x < canvas_width && y < canvas_height,
            "raster region must start inside the document canvas"
        );
        // Cell-aligned strip placements may need transparent right/bottom padding.
        // Render directly into the padded region instead of copying its pixels.
        let render_started = Instant::now();
        let mut pixels =
            tiny_skia::Pixmap::new(width, height).context("cannot allocate document viewport")?;
        let scale = ppi as f32 / 72.0;
        let transform =
            tiny_skia::Transform::from_row(scale, 0.0, 0.0, scale, -(x as f32), -(y as f32));
        resvg::render(&self.tree, transform, &mut pixels.as_mut());
        // resvg also draws content overflowing the SVG page. Keep that content
        // clipped to the original canvas, not exposed in cell-alignment padding.
        let visible_width = width.min(canvas_width - x) as usize * 4;
        let visible_height = height.min(canvas_height - y) as usize;
        let stride = width as usize * 4;
        let (inside, bottom) = pixels.data_mut().split_at_mut(visible_height * stride);
        bottom.fill(0);
        if visible_width < stride {
            for row in inside.chunks_exact_mut(stride) {
                row[visible_width..].fill(0);
            }
        }
        let render_elapsed = render_started.elapsed();
        Ok(Raster {
            pixels,
            render_elapsed,
        })
    }
}

// No document-supplied template, filter, defaults, or metadata reaches either writer.
// Only the HTML image subset is normalized; all remaining raw nodes are inert.
const READER: &str = "gfm+attributes+definition_lists+raw_attribute+tex_math_dollars+raw_html";

const PREAMBLE: &str = r##"
#set page(width: 600pt, height: auto, margin: 24pt, fill: md-background)
#set text(size: 11pt, fill: md-foreground, font: (
  "Libertinus Serif", "Noto Serif CJK SC", "Hiragino Mincho ProN", "Arial Unicode MS",
))
#set par(justify: false, leading: 0.65em)
#set heading(numbering: none)
#set smartquote(enabled: false)
#set terms(hanging-indent: 1.5em)
#set table(inset: 5pt, stroke: 0.4pt + md-muted)
#let md-color(color, body) = if color == none { body } else { text(fill: color, body) }
#show raw.where(block: false): it => md-color(md-inline-code, it)
#show strong: it => md-color(md-strong, it)
#show emph: it => md-color(md-emphasis, it)
#show heading: it => md-color(md-heading, it)
#show strike: it => md-color(md-strike, it)
#show quote.where(block: false): it => md-color(md-quote, it)
#show raw.where(block: true): it => block(
  width: 100%, inset: 9pt, radius: 3pt, fill: md-code-background, it,
)
#show quote.where(block: true): it => block(
  inset: (left: 10pt), stroke: (left: 2pt + md-muted), md-color(md-quote, it),
)
#let divider() = line(length: 100%, stroke: 0.5pt + md-muted)
#let md-entry(text, level, target, id) = context {
  let position = here().position()
  [#metadata((
    text: text, x: position.x / 1pt, y: position.y / 1pt,
    level: level, target: target, id: id,
  )) <mdterm-entry>]
}
#let md-code(text, lang) = {
  show raw.where(block: true): it => context {
    let position = it.location().position()
    [
      #metadata((
        text: text, x: position.x / 1pt, y: position.y / 1pt,
        level: none, target: none, id: none,
      )) <mdterm-entry>
      #it
    ]
  }
  raw(text, block: true, lang: lang, theme: "code.tmTheme")
}
"##;

pub fn render(source: Arc<Source>, options: RenderOptions) -> Result<Document> {
    ensure!(
        options.ppi > 0,
        "render resolution must be greater than zero"
    );
    let work = tempfile::Builder::new()
        .prefix("md-term-")
        .tempdir()
        .context("cannot create private rendering directory")?;

    let output = run(
        Command::new("pandoc")
            .arg("--from")
            .arg(READER)
            .arg("--to=json")
            .arg("--")
            .arg(source.path()),
        "reading Markdown with Pandoc",
    )?;
    let mut document: Value =
        serde_json::from_slice(&output).context("Pandoc returned invalid document JSON")?;
    document["meta"] = json!({});
    let blocks = document
        .get_mut("blocks")
        .context("Pandoc document has no blocks")?;
    let mut sanitizer = Sanitizer {
        base: source.directory(),
        work: work.path(),
        images: HashMap::new(),
        links: Vec::new(),
    };
    sanitizer.sanitize(blocks)?;
    let mut links = sanitizer.links;
    if blocks.as_array().is_some_and(Vec::is_empty) {
        *blocks = json!([raw_block("#box(width: 0pt, height: 0pt)")]);
    }
    let ast_path = work.path().join("document.json");
    fs::write(&ast_path, serde_json::to_vec(&document)?)
        .context("cannot write sanitized Pandoc document")?;
    let body = run(
        Command::new("pandoc")
            .arg("--from=json")
            .arg("--to=typst")
            .arg("--wrap=none")
            .arg("--")
            .arg(&ast_path),
        "converting sanitized Markdown to Typst",
    )?;
    let body = String::from_utf8(body).context("Pandoc emitted non-UTF-8 Typst")?;
    fs::write(work.path().join("code.tmTheme"), code_theme(options.dark))
        .context("cannot write syntax highlighting theme")?;
    let palette = if options.dark {
        ["#1e2030", "#c8d3f5", "#222436", "#636da6"]
    } else {
        ["#ffffff", "#24292f", "#f3f4f6", "#9ca3af"]
    };
    let mut typst_source = String::new();
    for (name, color) in ["background", "foreground", "code-background", "muted"]
        .into_iter()
        .zip(palette)
    {
        typst_source.push_str(&format!("#let md-{name} = rgb(\"{color}\")\n"));
    }
    for (name, color) in options.markup.colors(options.dark) {
        match color {
            Color::Inherit => writeln!(typst_source, "#let md-{name} = none")?,
            Color::Rgb(rgb) => writeln!(typst_source, "#let md-{name} = rgb(\"#{rgb:06x}\")")?,
        }
    }
    typst_source.push_str(PREAMBLE);
    typst_source.push_str(&body);
    let source_path = work.path().join("document.typ");
    fs::write(&source_path, typst_source).context("cannot write generated Typst document")?;
    let svg_path = work.path().join("document.svg");
    run(
        Command::new("typst")
            .arg("compile")
            .arg("--root")
            .arg(work.path())
            .arg(&source_path)
            .arg(&svg_path),
        "laying out document with Typst",
    )?;
    // Typst's SVG coordinates and navigation metadata are both in points.
    let svg_options = document_svg_options();
    let svg_source = fs::read_to_string(&svg_path).context("cannot read generated document SVG")?;
    let svg = usvg::roxmltree::Document::parse(&svg_source)
        .context("cannot parse generated document SVG")?;
    let tree = usvg::Tree::from_xmltree(&svg, &svg_options)
        .context("cannot parse generated document SVG")?;
    locate_links(&svg, &mut links)?;
    let query = run(
        Command::new("typst")
            .arg("query")
            .arg("--root")
            .arg(work.path())
            .arg("--field=value")
            .arg(&source_path)
            .arg("<mdterm-entry>"),
        "locating document search and navigation entries",
    )?;
    let entries = parse_entries(&query)?;
    Ok(Document {
        source,
        entries,
        links,
        tree,
    })
}

fn document_svg_options() -> usvg::Options<'static> {
    usvg::Options {
        dpi: 72.0,
        image_href_resolver: usvg::ImageHrefResolver {
            resolve_string: Box::new(|_, _| None),
            resolve_data: Box::new(|mime, data, options| {
                // Typst embeds SVG assets as data URLs. usvg's default loader
                // drops their nested images; allow raster data but not file paths
                // or recursive SVG documents.
                if mime == "image/svg+xml" {
                    usvg::Tree::from_data(&data, &svg_asset_options())
                        .ok()
                        .map(usvg::ImageKind::SVG)
                } else {
                    svg_raster_data(mime, data, options)
                }
            }),
        },
        ..usvg::Options::default()
    }
}

fn svg_asset_options() -> usvg::Options<'static> {
    usvg::Options {
        image_href_resolver: usvg::ImageHrefResolver {
            resolve_string: Box::new(|_, _| None),
            resolve_data: Box::new(svg_raster_data),
        },
        ..usvg::Options::default()
    }
}

fn svg_raster_data(mime: &str, data: Arc<Vec<u8>>, _: &usvg::Options) -> Option<usvg::ImageKind> {
    match mime {
        "image/jpg" | "image/jpeg" => Some(usvg::ImageKind::JPEG(data)),
        "image/png" => Some(usvg::ImageKind::PNG(data)),
        "image/gif" => Some(usvg::ImageKind::GIF(data)),
        "image/webp" => Some(usvg::ImageKind::WEBP(data)),
        _ => None,
    }
}

fn stage_svg(data: &[u8], destination: &Path) -> Result<()> {
    static FONTS: LazyLock<Arc<usvg::fontdb::Database>> = LazyLock::new(|| {
        let mut fonts = usvg::fontdb::Database::new();
        fonts.load_system_fonts();
        Arc::new(fonts)
    });
    let options = usvg::Options {
        fontdb: Arc::clone(&FONTS),
        ..svg_asset_options()
    };
    // Serialize the resolved tree before Typst can load any linked images.
    // Embedded raster data survives, and text is written as font outlines.
    let tree = usvg::Tree::from_data(data, &options)?;
    fs::write(
        destination,
        tree.to_string(&usvg::WriteOptions {
            indent: usvg::Indent::None,
            ..usvg::WriteOptions::default()
        }),
    )?;
    Ok(())
}

/// Export never truncates an existing file, including a dangling symlink.
pub fn export(source: Arc<Source>, output: &Path, options: RenderOptions) -> Result<()> {
    // Fail cheaply before rendering, while create_new below closes the race.
    match fs::symlink_metadata(output) {
        Ok(_) => bail!("output already exists: {}", output.display()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("cannot inspect export destination"),
    }
    let ppi = options.ppi;
    let document = render(source, options)?;
    let (width, height) = document.dimensions(ppi);
    let raster = document.rasterize(ppi, 0, 0, width, height)?;
    let png = raster
        .pixels
        .encode_png()
        .context("cannot encode exported PNG")?;
    let mut destination = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(output)
        .with_context(|| format!("cannot create export {}", output.display()))?;
    let written = (|| -> io::Result<()> {
        destination.write_all(&png)?;
        destination.sync_all()
    })();
    if let Err(error) = written {
        drop(destination);
        let _ = fs::remove_file(output);
        return Err(error).context("cannot write exported PNG");
    }
    Ok(())
}

fn run(command: &mut Command, stage: &str) -> Result<Vec<u8>> {
    let output = command.stdin(Stdio::null()).output().with_context(|| {
        format!(
            "{stage}: cannot start {:?}; install pandoc and typst and ensure they are on PATH",
            command.get_program()
        )
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("{stage} failed ({}):\n{}", output.status, stderr.trim());
    }
    Ok(output.stdout)
}

fn code_theme(dark: bool) -> String {
    let [comment, keyword, string, constant, entity, function] = if dark {
        [
            "#828bb8", "#c099ff", "#c3e88d", "#ff966c", "#86e1fc", "#82aaff",
        ]
    } else {
        [
            "#6e7781", "#cf222e", "#0a3069", "#0550ae", "#953800", "#8250df",
        ]
    };
    format!(
        r##"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>name</key><string>mdterm</string>
<key>settings</key><array>
<dict><key>settings</key><dict/></dict>
<dict><key>scope</key><string>comment</string>
<key>settings</key><dict><key>foreground</key><string>{comment}</string></dict></dict>
<dict><key>scope</key><string>keyword, storage</string>
<key>settings</key><dict><key>foreground</key><string>{keyword}</string></dict></dict>
<dict><key>scope</key><string>string</string>
<key>settings</key><dict><key>foreground</key><string>{string}</string></dict></dict>
<dict><key>scope</key><string>constant</string>
<key>settings</key><dict><key>foreground</key><string>{constant}</string></dict></dict>
<dict><key>scope</key><string>entity.name, entity.other.attribute-name, support</string>
<key>settings</key><dict><key>foreground</key><string>{entity}</string></dict></dict>
<dict><key>scope</key><string>entity.name.function, support.function</string>
<key>settings</key><dict><key>foreground</key><string>{function}</string></dict></dict>
</array></dict></plist>
"##
    )
}

struct Sanitizer<'a> {
    base: &'a Path,
    work: &'a Path,
    images: HashMap<PathBuf, String>,
    links: Vec<Link>,
}

impl Sanitizer<'_> {
    fn sanitize(&mut self, blocks: &mut Value) -> Result<()> {
        normalize_html_images(blocks, &mut Vec::new());
        self.walk(blocks)
    }

    fn walk(&mut self, node: &mut Value) -> Result<()> {
        // Strip every attribute class/key-value pair, including table-cell attributes.
        // The Typst writer interprets typst:* values as executable expressions.
        if let Some(array) = node.as_array_mut() {
            if is_attribute(array) {
                array[1] = json!([]);
                array[2] = json!([]);
                return Ok(());
            }
            for child in array {
                self.walk(child)?;
            }
            return Ok(());
        }
        let Some(kind) = node.get("t").and_then(Value::as_str).map(str::to_owned) else {
            return Ok(());
        };
        if kind == "RawInline" || kind == "RawBlock" {
            let block = kind == "RawBlock";
            let text = node["c"][1].as_str().unwrap_or_default();
            *node = json!({
                "t": if block { "CodeBlock" } else { "Code" },
                "c": [["", [], []], text],
            });
        }
        let centered = node["t"] == "CenteredImage";
        if centered {
            node["t"] = json!("Para");
        }
        let kind = node["t"].as_str().unwrap_or_default().to_owned();
        if kind == "CodeBlock" {
            // Only quoted text and a language tag reach Typst, never writer attributes.
            let code = node["c"][1].as_str().unwrap_or_default();
            let lang = node["c"][0][1][0].as_str();
            *node = raw_block(&format!(
                "#md-code({}, {})",
                typst_string(code),
                lang.map_or_else(|| "none".to_owned(), typst_string),
            ));
            return Ok(());
        }
        if kind == "DefinitionList" {
            if let Some(items) = node["c"].as_array_mut() {
                for item in items {
                    let text = plain_text(&item[0]);
                    self.walk(item)?;
                    if !text.is_empty() {
                        if let Some(term) = item[0].as_array_mut() {
                            term.insert(0, raw_inline(&marker(&text, None, None, None)));
                        }
                    }
                }
            }
            return Ok(());
        }
        let searchable = matches!(
            kind.as_str(),
            "Plain" | "Para" | "Header" | "Link" | "LineBlock"
        );
        let text = if searchable {
            plain_text(node)
        } else {
            String::new()
        };
        let level = (kind == "Header").then(|| node["c"][0].as_u64()).flatten();
        let id = if kind == "Header" {
            node["c"][1][0]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        } else {
            None
        };
        let target = if kind == "Link" {
            node["c"][2][0].as_str().map(str::to_owned)
        } else {
            None
        };
        // HtmlImage attributes were generated by the normalizer, not the reader.
        if kind != "HtmlImage"
            && let Some(content) = node.get_mut("c")
        {
            self.walk(content)?;
        }
        match kind.as_str() {
            "Image" | "HtmlImage" => {
                node["t"] = json!("Image");
                let url = node["c"][2][0].as_str().unwrap_or_default().to_owned();
                match self.stage_image(&url)? {
                    Some(resource) => node["c"][2][0] = json!(resource),
                    None => {
                        let alt = plain_text(node);
                        *node = json!({"t": "Str", "c": format!("[image: {alt} ({url})]")});
                    }
                }
            }
            "Link" => {
                // Opaque SVG destinations keep source URLs out of XML attributes.
                let mut inlines = node["c"][1].as_array().cloned().unwrap_or_default();
                inlines.insert(
                    0,
                    raw_inline(&format!(
                        "{}#md-color(md-link)[#link(\"mdterm:{}\")[",
                        marker(&text, None, target.as_deref(), None),
                        self.links.len(),
                    )),
                );
                inlines.push(raw_inline("]]"));
                self.links.push(Link {
                    target: target.unwrap_or_default(),
                    regions: Vec::new(),
                });
                *node = json!({"t": "Span", "c": [["", [], []], inlines]});
            }
            "Header" | "Plain" | "Para" => {
                let inlines = if kind == "Header" {
                    &mut node["c"][2]
                } else {
                    &mut node["c"]
                };
                if centered {
                    let inlines = inlines.as_array_mut().unwrap();
                    inlines.insert(0, raw_inline("#align(center)["));
                    inlines.push(raw_inline("]"));
                }
                if !text.trim().is_empty() {
                    if let Some(inlines) = inlines.as_array_mut() {
                        inlines.insert(0, raw_inline(&marker(&text, level, None, id.as_deref())));
                    }
                }
            }
            "LineBlock" => {
                if let Some(first) = node["c"]
                    .as_array_mut()
                    .and_then(|lines| lines.first_mut())
                    .and_then(Value::as_array_mut)
                {
                    first.insert(0, raw_inline(&marker(&text, None, None, None)));
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn stage_image(&mut self, url: &str) -> Result<Option<String>> {
        // Never fetch URLs: layout cannot cause network requests, template imports,
        // or access to paths outside the explicit local image references.
        let local = if let Some(path) = url.strip_prefix("file://localhost/") {
            format!("/{path}")
        } else if let Some(path) = url.strip_prefix("file:///") {
            format!("/{path}")
        } else if has_scheme(url) || url.starts_with("//") {
            return Ok(None);
        } else {
            url.to_owned()
        };
        let local = local.split(['?', '#']).next().unwrap_or_default();
        let decoded =
            percent_decode(local).with_context(|| format!("invalid local image URL {url:?}"))?;
        let path = self.base.join(decoded);
        let path = fs::canonicalize(&path)
            .with_context(|| format!("cannot resolve local image {}", path.display()))?;
        if let Some(staged) = self.images.get(&path) {
            return Ok(Some(staged.clone()));
        }
        ensure!(
            path.is_file(),
            "local image is not a file: {}",
            path.display()
        );
        let extension = path
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or("image");
        // Generated names, not source names, are passed through the Typst writer.
        let extension: String = extension
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .collect();
        let staged = format!("resource-{}.{}", self.images.len(), extension);
        let destination = self.work.join(&staged);
        (|| -> Result<()> {
            // Typst matches known extensions case-sensitively, then sniffs unknown ones.
            if matches!(
                extension.as_str(),
                "png" | "jpg" | "jpeg" | "gif" | "webp" | "pdf"
            ) {
                fs::copy(&path, &destination)?;
            } else {
                let data = fs::read(&path)?;
                if matches!(extension.as_str(), "svg" | "svgz")
                    || data.starts_with(b"\x1f\x8b")
                    || data[..data.len().min(2048)]
                        .windows(SVG_NAMESPACE.len())
                        .any(|bytes| bytes == SVG_NAMESPACE)
                {
                    stage_svg(&data, &destination)?;
                } else {
                    fs::write(&destination, data)?;
                }
            }
            Ok(())
        })()
        .with_context(|| format!("cannot stage local image {}", path.display()))?;
        self.images.insert(path, staged.clone());
        Ok(Some(staged))
    }
}

const SVG_NAMESPACE: &[u8] = b"http://www.w3.org/2000/svg";

struct OpenHtmlTag {
    name: HtmlString,
    foreign: bool,
}

fn normalize_html_images(node: &mut Value, open: &mut Vec<OpenHtmlTag>) {
    if let Some(items) = node.as_array_mut() {
        for item in items {
            normalize_html_images(item, open);
        }
        return;
    }
    match node.get("t").and_then(Value::as_str) {
        Some("RawBlock") if node["c"][0] == "html" => {
            let html = node["c"][1].as_str().unwrap_or_default();
            if open.is_empty()
                && let Some((tag, centered)) = html_block_image(html)
                && let Some(image) = html_image(&tag)
            {
                *node = json!({"t": if centered { "CenteredImage" } else { "Para" }, "c": [image]});
            } else {
                track_html_tags(html_tokens(html), open);
            }
        }
        Some("RawInline") if node["c"][0] == "html" => {
            if let Some(image) = html_inline_image(node["c"][1].as_str().unwrap_or_default(), open)
            {
                *node = image;
            }
        }
        _ => {
            if let Some(content) = node.get_mut("c") {
                normalize_html_images(content, open);
            }
        }
    }
}

fn html_inline_image(html: &str, open: &mut Vec<OpenHtmlTag>) -> Option<Value> {
    let mut tokens = html_tokens(html).peekable();
    let first = tokens.next()?;
    if let Token::StartTag(tag) = &first
        && tag.name == b"img"
        && open.is_empty()
        && tokens.peek().is_none()
    {
        return html_image(tag);
    }
    track_html_tags(std::iter::once(first).chain(tokens), open);
    None
}

fn track_html_tags(tokens: impl Iterator<Item = Token<()>>, open: &mut Vec<OpenHtmlTag>) {
    // GFM splits HTML across inline and block nodes. Preserve context across both.
    for token in tokens {
        // GFM can emit apparent tags inside raw text as separate inline nodes.
        let parent = open.last();
        if let Some(parent) = parent
            && !parent.foreign
            && matches!(
                parent.name.as_ref(),
                b"textarea"
                    | b"title"
                    | b"script"
                    | b"style"
                    | b"xmp"
                    | b"iframe"
                    | b"noembed"
                    | b"noframes"
                    | b"noscript"
                    | b"plaintext"
            )
        {
            if parent.name != b"plaintext"
                && matches!(token, Token::EndTag(tag) if tag.name == parent.name)
            {
                open.pop();
            }
            continue;
        }
        match token {
            Token::StartTag(tag)
                if !matches!(
                    tag.name.as_ref(),
                    b"area"
                        | b"base"
                        | b"br"
                        | b"col"
                        | b"embed"
                        | b"hr"
                        | b"img"
                        | b"input"
                        | b"link"
                        | b"meta"
                        | b"param"
                        | b"source"
                        | b"track"
                        | b"wbr"
                ) =>
            {
                let foreign = matches!(tag.name.as_ref(), b"svg" | b"math")
                    || parent.is_some_and(|tag| tag.foreign);
                // HTML ignores the self-closing slash on non-void HTML elements.
                if !tag.self_closing || !foreign {
                    open.push(OpenHtmlTag {
                        name: tag.name,
                        foreign,
                    });
                }
            }
            Token::EndTag(tag) => {
                if let Some(index) = open.iter().rposition(|open| open.name == tag.name) {
                    open.truncate(index);
                }
            }
            _ => {}
        }
    }
}

fn html_image(tag: &StartTag<()>) -> Option<Value> {
    let attr = |name: &[u8]| std::str::from_utf8(&tag.attributes.get(name)?.value).ok();
    let src = attr(b"src")?.trim_ascii();
    if src.is_empty() {
        return None;
    }
    let alt = attr(b"alt").unwrap_or_default();
    let width = attr(b"width")
        .and_then(|s| s.trim_ascii().parse::<u32>().ok())
        .filter(|&width| width > 0);
    // Older Pandoc Typst writers emit lengths verbatim; Typst has no px unit.
    let dimensions = width.map_or_else(
        || json!([]),
        |width| json!([["width", format!("{}pt", f64::from(width) * 0.75)]]),
    );
    Some(
        json!({"t": "HtmlImage", "c": [["", [], dimensions], [{"t": "Str", "c": alt}], [src, ""]]}),
    )
}

fn html_tokens(html: &str) -> impl Iterator<Item = Token<()>> + '_ {
    Tokenizer::new(html)
        .flatten()
        .filter(|token| !matches!(token, Token::String(text) if text.value.trim_ascii().is_empty()))
}

fn html_block_image(html: &str) -> Option<(StartTag<()>, bool)> {
    let mut tokens = html_tokens(html);
    let Token::StartTag(first) = tokens.next()? else {
        return None;
    };
    let (image, centered) = if first.name == b"p" && !first.self_closing {
        let Token::StartTag(image) = tokens.next()? else {
            return None;
        };
        let Token::EndTag(end) = tokens.next()? else {
            return None;
        };
        if end.name != b"p" {
            return None;
        }
        let centered = first
            .attributes
            .get(b"align".as_slice())
            .is_some_and(|align| align.value.trim_ascii().eq_ignore_ascii_case(b"center"));
        (image, centered)
    } else {
        (first, false)
    };
    (image.name == b"img" && tokens.next().is_none()).then_some((image, centered))
}

fn is_attribute(array: &[Value]) -> bool {
    array.len() == 3
        && array[0].is_string()
        && array[1]
            .as_array()
            .is_some_and(|items| items.iter().all(Value::is_string))
        && array[2].as_array().is_some_and(|items| {
            items.iter().all(|item| {
                item.as_array()
                    .is_some_and(|pair| pair.len() == 2 && pair.iter().all(Value::is_string))
            })
        })
}

fn raw_inline(source: &str) -> Value {
    json!({"t": "RawInline", "c": ["typst", source]})
}

fn raw_block(source: &str) -> Value {
    json!({"t": "RawBlock", "c": ["typst", source]})
}

fn typst_string(text: &str) -> String {
    let mut result = String::with_capacity(text.len() + 2);
    result.push('"');
    for ch in text.chars() {
        match ch {
            '"' => result.push_str("\\\""),
            '\\' => result.push_str("\\\\"),
            '\n' => result.push_str("\\n"),
            '\r' => result.push_str("\\r"),
            '\t' => result.push_str("\\t"),
            ch if ch.is_control() => result.push_str(&format!("\\u{{{:x}}}", ch as u32)),
            ch => result.push(ch),
        }
    }
    result.push('"');
    result
}

fn marker(text: &str, level: Option<u64>, target: Option<&str>, id: Option<&str>) -> String {
    format!(
        "#md-entry({}, {}, {}, {})",
        typst_string(text),
        level.map_or_else(|| "none".to_owned(), |level| level.to_string()),
        target.map_or_else(|| "none".to_owned(), typst_string),
        id.map_or_else(|| "none".to_owned(), typst_string),
    )
}

fn plain_text(node: &Value) -> String {
    fn append(node: &Value, out: &mut String) {
        if let Some(items) = node.as_array() {
            for item in items {
                append(item, out);
            }
            return;
        }
        let content = &node["c"];
        match node["t"].as_str().unwrap_or_default() {
            "Str" => out.push_str(content.as_str().unwrap_or_default()),
            "Space" | "SoftBreak" => out.push(' '),
            "LineBreak" => out.push('\n'),
            "Code" | "CodeBlock" | "Math" | "RawInline" | "RawBlock" => {
                out.push_str(content[1].as_str().unwrap_or_default());
            }
            "Header" => append(&content[2], out),
            "Link" | "Image" | "HtmlImage" | "Span" | "Cite" | "Quoted" => append(&content[1], out),
            _ if node.is_object() => append(content, out),
            _ => {}
        }
    }
    let mut text = String::new();
    append(node, &mut text);
    text
}

fn has_scheme(url: &str) -> bool {
    let Some((scheme, _)) = url.split_once(':') else {
        return false;
    };
    !scheme.is_empty()
        && scheme.starts_with(|ch: char| ch.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.'))
}

fn percent_decode(input: &str) -> Result<String> {
    let bytes = input.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            ensure!(index + 2 < bytes.len(), "incomplete percent escape");
            let high = (bytes[index + 1] as char)
                .to_digit(16)
                .context("invalid percent escape")?;
            let low = (bytes[index + 2] as char)
                .to_digit(16)
                .context("invalid percent escape")?;
            decoded.push((high * 16 + low) as u8);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).context("image URL is not UTF-8")
}

fn locate_links(svg: &usvg::roxmltree::Document<'_>, links: &mut [Link]) -> Result<()> {
    for node in svg.descendants().filter(|node| node.has_tag_name("a")) {
        let Some(index) = node
            .attribute("href")
            .or_else(|| node.attribute(("http://www.w3.org/1999/xlink", "href")))
            .and_then(|href| href.strip_prefix("mdterm:"))
        else {
            continue;
        };
        let link = links
            .get_mut(
                index
                    .parse::<usize>()
                    .context("invalid SVG link identifier")?,
            )
            .context("unknown SVG link identifier")?;
        for rect in node.descendants().filter(|node| node.has_tag_name("rect")) {
            let number = |name| -> Result<f64> {
                rect.attribute(name)
                    .unwrap_or("0")
                    .parse()
                    .context("invalid SVG link bounds")
            };
            let (x, y, width, height) = (
                number("x")?,
                number("y")?,
                number("width")?,
                number("height")?,
            );
            if width <= 0.0 || height <= 0.0 {
                continue;
            }
            let mut corners = [
                (x, y),
                (x + width, y),
                (x, y + height),
                (x + width, y + height),
            ];
            for ancestor in rect.ancestors() {
                if let Some(transform) = ancestor.attribute("transform") {
                    let transform: svgtypes::Transform =
                        transform.parse().context("invalid SVG link transform")?;
                    for (x, y) in &mut corners {
                        (*x, *y) = (
                            transform.a * *x + transform.c * *y + transform.e,
                            transform.b * *x + transform.d * *y + transform.f,
                        );
                    }
                }
            }
            ensure!(
                corners.iter().all(|(x, y)| x.is_finite() && y.is_finite()),
                "SVG link has invalid coordinates"
            );
            link.regions.push(LinkRegion {
                left: corners
                    .iter()
                    .map(|(x, _)| *x)
                    .fold(f64::INFINITY, f64::min),
                top: corners
                    .iter()
                    .map(|(_, y)| *y)
                    .fold(f64::INFINITY, f64::min),
                right: corners
                    .iter()
                    .map(|(x, _)| *x)
                    .fold(f64::NEG_INFINITY, f64::max),
                bottom: corners
                    .iter()
                    .map(|(_, y)| *y)
                    .fold(f64::NEG_INFINITY, f64::max),
            });
        }
    }
    Ok(())
}

fn parse_entries(query: &[u8]) -> Result<Vec<Entry>> {
    #[derive(Deserialize)]
    struct LocatedEntry {
        text: String,
        x: f64,
        y: f64,
        level: Option<u8>,
        target: Option<String>,
        id: Option<String>,
    }
    let entries: Vec<LocatedEntry> =
        serde_json::from_slice(query).context("Typst returned invalid navigation metadata")?;
    entries
        .into_iter()
        .map(|entry| {
            ensure!(
                entry.x.is_finite() && entry.y.is_finite() && entry.x >= 0.0 && entry.y >= 0.0,
                "Typst navigation entry has invalid coordinates"
            );
            Ok(Entry {
                text: entry.text,
                x: entry.x,
                y: entry.y,
                level: entry.level,
                target: entry.target,
                id: entry.id,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_regions_follow_wrapping_transforms_and_adjacent_cell_targets() {
        let svg = usvg::roxmltree::Document::parse(
            r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="200" height="70">
<g transform="translate(20 30)">
  <a href="mdterm:0" transform="scale(2)">
    <rect x="1" y="2" width="10" height="4"/>
    <rect x="1" y="12" width="10" height="4"/>
  </a>
  <a xlink:href="mdterm:1" transform="translate(22 4)"><rect width="10" height="8"/></a>
</g>
<a href="mdterm:1" transform="translate(190 20)"><rect width="40" height="8"/></a>
</svg>"#,
        )
        .unwrap();
        let mut links = vec![
            Link {
                target: "https://example.com?a=1&b=2".into(),
                regions: Vec::new(),
            },
            Link {
                target: "#other".into(),
                regions: Vec::new(),
            },
        ];
        locate_links(&svg, &mut links).unwrap();
        let document = Document {
            source: Arc::new(Source::File(PathBuf::new())),
            entries: Vec::new(),
            links,
            tree: usvg::Tree::from_xmltree(&svg, &usvg::Options::default()).unwrap(),
        };
        assert_eq!(
            document.link_at([23.0, 35.0, 1.0, 1.0]),
            Some("https://example.com?a=1&b=2")
        );
        assert_eq!(
            document.link_at([23.0, 55.0, 1.0, 1.0]),
            Some("https://example.com?a=1&b=2")
        );
        assert_eq!(document.link_at([23.0, 44.0, 1.0, 1.0]), None);
        assert_eq!(document.link_at([41.0, 35.0, 4.0, 1.0]), Some("#other"));
        // A tiny link remains clickable when it touches only a cell's corner.
        assert_eq!(
            document.link_at([21.9, 33.9, 0.2, 0.2]),
            Some("https://example.com?a=1&b=2")
        );
        assert_eq!(document.link_at([205.0, 21.0, 1.0, 1.0]), None);
    }

    #[test]
    fn typst_strings_cannot_escape_into_code() {
        assert_eq!(
            typst_string("\"\\\n\r\t\0#[]"),
            "\"\\\"\\\\\\n\\r\\t\\u{0}#[]\""
        );
        assert_eq!(typst_string("雪"), "\"雪\"");
    }

    #[test]
    fn navigation_entries_preserve_canvas_coordinates() {
        let entries = parse_entries(br##"[{"text":"heading","x":24.5,"y":9000.25,"level":2,"target":null,"id":"heading"},{"text":"link","x":150,"y":42,"level":null,"target":"#heading","id":null}]"##).unwrap();
        assert_eq!((entries[0].x, entries[0].y), (24.5, 9000.25));
        assert_eq!(entries[0].level, Some(2));
        assert_eq!(entries[0].id.as_deref(), Some("heading"));
        assert_eq!((entries[1].x, entries[1].y), (150.0, 42.0));
        assert_eq!(entries[1].target.as_deref(), Some("#heading"));
        for query in [
            br#"[{"text":"bad","x":-1,"y":0}]"#.as_slice(),
            br#"[{"text":"bad","x":0,"y":-1}]"#.as_slice(),
            br#"[{"text":"bad","x":0,"y":1e999}]"#.as_slice(),
            br#"[{"text":"bad","x":0}]"#.as_slice(),
        ] {
            assert!(parse_entries(query).is_err());
        }
    }

    #[test]
    fn rasterization_scales_points_and_allocates_only_requested_region() {
        let tree = usvg::Tree::from_str(
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="72pt" height="144pt" viewBox="0 0 72 144"><rect width="84" height="156" fill="white"/><rect x="18" y="72" width="18" height="18" fill="#ff0000"/></svg>"##,
            &usvg::Options {
                dpi: 72.0,
                ..usvg::Options::default()
            },
        )
        .unwrap();
        let document = Document {
            source: Arc::new(Source::File(PathBuf::new())),
            entries: Vec::new(),
            links: Vec::new(),
            tree,
        };
        assert_eq!(document.dimensions(72), (72, 144));
        assert_eq!(document.dimensions(144), (144, 288));
        let raster = document.rasterize(144, 36, 144, 36, 36).unwrap();
        assert_eq!((raster.pixels.width(), raster.pixels.height()), (36, 36));
        assert_eq!(raster.pixels.pixel(18, 18).unwrap().demultiply().red(), 255);
        assert_eq!(raster.pixels.pixel(18, 18).unwrap().demultiply().green(), 0);
        assert_eq!(raster.pixels.pixel(18, 18).unwrap().alpha(), 255);
        let padded = document.rasterize(144, 140, 284, 12, 12).unwrap();
        // The background extends past both page edges, but padding stays clear.
        assert_eq!(padded.pixels.pixel(3, 3).unwrap().alpha(), 255);
        assert_eq!(padded.pixels.pixel(4, 3).unwrap().alpha(), 0);
        assert_eq!(padded.pixels.pixel(3, 4).unwrap().alpha(), 0);
        assert!(document.rasterize(144, 144, 0, 1, 1).is_err());
        assert!(document.rasterize(0, 0, 0, 1, 1).is_err());
    }

    #[test]
    fn svg_assets_render_embedded_raster_images_but_not_file_references() {
        use base64::{Engine, engine::general_purpose::STANDARD};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pixel.png");
        let mut pixel = tiny_skia::Pixmap::new(1, 1).unwrap();
        pixel.fill(tiny_skia::Color::from_rgba8(255, 0, 0, 255));
        let png = pixel.encode_png().unwrap();
        fs::write(&path, &png).unwrap();
        let embedded = STANDARD.encode(png);
        let source = dir.path().join("source.svg");
        fs::write(
            &source,
            format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="2" height="1"><image width="1" height="1" href="data:image/png;base64,{embedded}"/><image x="1" width="1" height="1" href="pixel.png"/></svg>"#
            ),
        )
        .unwrap();
        let work = tempfile::tempdir().unwrap();
        let staged = Sanitizer {
            base: dir.path(),
            work: work.path(),
            images: HashMap::new(),
            links: Vec::new(),
        }
        .stage_image("source.svg")
        .unwrap()
        .unwrap();
        let staged = fs::read_to_string(work.path().join(staged)).unwrap();
        assert!(!staged.contains("pixel.png"), "{staged}");
        let asset = STANDARD.encode(staged);
        let document = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="2" height="1"><image width="2" height="1" href="data:image/svg+xml;base64,{asset}"/></svg>"#
        );
        let tree = usvg::Tree::from_str(&document, &document_svg_options()).unwrap();
        let mut output = tiny_skia::Pixmap::new(2, 1).unwrap();
        resvg::render(
            &tree,
            tiny_skia::Transform::identity(),
            &mut output.as_mut(),
        );
        assert_eq!(output.pixel(0, 0).unwrap().red(), 255);
        assert_eq!(output.pixel(1, 0).unwrap().alpha(), 0);
    }

    #[test]
    fn distant_clipped_regions_keep_document_pixel_coordinates() {
        let mut svg = String::from(
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="144pt" height="150144pt" viewBox="0 0 144 150144"><defs><clipPath id="page"><rect width="144" height="150144"/></clipPath><clipPath id="tile"><rect width="72" height="72"/></clipPath></defs><g clip-path="url(#page)"><rect width="144" height="150144" fill="white"/>"##,
        );
        for y in [24, 50024, 150024] {
            svg.push_str(&format!(
                r##"<g transform="translate(24 {y})" clip-path="url(#tile)"><rect width="72" height="72" fill="#ff0000"/><path d="M 18 18 H 54 V 54 H 18 Z" fill="#00ff00"/></g>"##,
            ));
        }
        svg.push_str("</g></svg>");
        let tree = usvg::Tree::from_str(
            &svg,
            &usvg::Options {
                dpi: 72.0,
                ..usvg::Options::default()
            },
        )
        .unwrap();
        let document = Document {
            source: Arc::new(Source::File(PathBuf::new())),
            entries: Vec::new(),
            links: Vec::new(),
            tree,
        };
        // Visit far-apart regions and then jump back, at native, startup, and
        // maximum resolutions. Neither a full-document pixmap nor cache reuse
        // may affect the coordinates passed into resvg's clip transforms.
        for ppi in [72, 240, 576] {
            let scale = ppi / 24;
            for y in [50024, 24, 150024, 50024] {
                let raster = document
                    .rasterize(ppi, 8 * scale, y * scale / 3, 24 * scale, 24 * scale)
                    .unwrap();
                assert_eq!(
                    (raster.pixels.width(), raster.pixels.height()),
                    (24 * scale, 24 * scale)
                );
                let red = raster.pixels.pixel(scale, scale).unwrap().demultiply();
                let green = raster
                    .pixels
                    .pixel(12 * scale, 12 * scale)
                    .unwrap()
                    .demultiply();
                assert_eq!(
                    [red.red(), red.green(), red.blue(), red.alpha()],
                    [255, 0, 0, 255]
                );
                assert_eq!(
                    [green.red(), green.green(), green.blue(), green.alpha()],
                    [0, 255, 0, 255]
                );
            }
        }
    }

    #[test]
    fn writer_attributes_cannot_inject_typst_code() {
        let work = tempfile::tempdir().unwrap();
        let mut sanitizer = Sanitizer {
            base: work.path(),
            work: work.path(),
            images: HashMap::new(),
            links: Vec::new(),
        };
        let mut ast = json!([
            {"t":"Header", "c":[1,["anchor",["typst:no-figure"],[["typst:fill", "panic(\"injected\")"]]],[{"t":"Str","c":"Title"}]]},
            {"t":"Span", "c":[["",[],[["typst:text:fill","panic(\"injected\")"]]],[{"t":"Str","c":"safe"}]]}
        ]);
        sanitizer.walk(&mut ast).unwrap();
        assert_eq!(ast[0]["c"][1], json!(["anchor", [], []]));
        assert_eq!(ast[1]["c"][0], json!(["", [], []]));
    }

    #[test]
    fn html_images_use_local_staging_and_leave_other_html_inert() {
        let base = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        fs::write(base.path().join("logo & icon.png"), b"image asset").unwrap();
        let mut sanitizer = Sanitizer {
            base: base.path(),
            work: work.path(),
            images: HashMap::new(),
            links: Vec::new(),
        };
        let remote = r#"<img src="https&#58;//example.com/logo.svg" alt="Remote &amp; icon">"#;
        let mut ast = json!([
            {"t":"RawBlock", "c":["html", "<p align='CENTER'>\n <IMG src='logo &amp; icon.png' width=180 onerror='ignored'>\n</p>\n"]},
            {"t":"Para", "c":[{"t":"RawInline", "c":["html", "<img src='logo &amp; icon.png' alt='Logo' width='#panic()' />"]}]},
            {"t":"RawBlock", "c":["html", remote]},
            {"t":"RawBlock", "c":["html", "<p><img src=missing.svg>Caption</p>"]},
            {"t":"RawBlock", "c":["typst", "<img src=missing.svg>"]},
            {"t":"RawInline", "c":["html", "<img alt='No source'>"]}
        ]);
        sanitizer.sanitize(&mut ast).unwrap();
        let block = &ast[0]["c"];
        assert_eq!(block[0], raw_inline("#align(center)["));
        assert_eq!(block[2], raw_inline("]"));
        let image = &block[1]["c"];
        assert_eq!(image[0], json!(["", [], [["width", "135pt"]]]));
        let staged = image[2][0].as_str().unwrap();
        assert_eq!(fs::read(work.path().join(staged)).unwrap(), b"image asset");
        assert_eq!(ast[1]["c"][1]["c"][2][0], staged);
        assert_eq!(ast[1]["c"][1]["c"][0], json!(["", [], []]));
        assert_eq!(
            ast[2]["c"][1]["c"],
            "[image: Remote & icon (https://example.com/logo.svg)]"
        );
        assert_eq!(
            ast[3]["c"][1],
            r#"#md-code("<p><img src=missing.svg>Caption</p>", none)"#
        );
        assert_eq!(ast[4]["c"][1], r#"#md-code("<img src=missing.svg>", none)"#);
        assert_eq!(ast[5]["c"][1], "<img alt='No source'>");
    }

    #[test]
    #[ignore = "requires Pandoc and Typst on PATH"]
    fn html_images_render_from_markdown_and_use_alt_text_for_navigation() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("asset.PNG"),
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="50"><rect width="100" height="50" fill="red"/><image width="50" height="50" href="missing.png"/></svg>"#,
        )
        .unwrap();
        let source = dir.path().join("README.md");
        fs::write(
            &source,
            r#"<p align="center">
  <img src="asset.PNG" alt="Centered image" width="180">
</p>

Before <svg/> and <math/>. Also <svg><title/></svg>.

Before <span><textarea></span><img src="missing.png"></textarea></span>.

Before <textarea/>

<img src="missing.png">

</textarea>

After that, the textarea is closed.

See [<img src="asset.PNG" alt="A &amp; B" width="40">](guide.md).
"#,
        )
        .unwrap();
        let document = render(
            Arc::new(Source::file(&source).unwrap()),
            RenderOptions {
                dark: false,
                ppi: 72,
                markup: Arc::new(Markup::default()),
            },
        )
        .unwrap();
        assert!(
            document
                .entries
                .iter()
                .any(|entry| entry.text == "See A & B.")
        );
        assert!(
            document.entries.iter().any(|entry| {
                entry.text == "A & B" && entry.target.as_deref() == Some("guide.md")
            })
        );
        let (width, height) = document.dimensions(72);
        let output = document.rasterize(72, 0, 0, width, height).unwrap().pixels;
        let first_red_row = (0..height)
            .find_map(|y| {
                let mut red = (0..width).filter(|&x| {
                    let pixel = output.pixel(x, y).unwrap();
                    pixel.red() == 255 && pixel.green() == 0
                });
                red.next().map(|first| (first, 1 + red.count()))
            })
            .unwrap();
        assert!((232..=233).contains(&first_red_row.0));
        assert!((134..=136).contains(&first_red_row.1));
    }

    #[test]
    fn images_resolve_from_document_directory_and_are_staged_once() {
        let base = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        fs::write(base.path().join("雪 #1.png"), b"image bytes").unwrap();
        let mut sanitizer = Sanitizer {
            base: base.path(),
            work: work.path(),
            images: HashMap::new(),
            links: Vec::new(),
        };
        let first = sanitizer
            .stage_image("%E9%9B%AA%20%231.png")
            .unwrap()
            .unwrap();
        let second = sanitizer.stage_image("雪%20%231.png").unwrap().unwrap();
        assert_eq!(first, second);
        assert_eq!(fs::read(work.path().join(first)).unwrap(), b"image bytes");
        assert!(
            sanitizer
                .stage_image("https://example.com/image.png")
                .unwrap()
                .is_none()
        );
        assert!(
            sanitizer
                .stage_image("//example.com/image.png")
                .unwrap()
                .is_none()
        );
        assert!(percent_decode("%xy").is_err());
    }
}
