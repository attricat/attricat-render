//! Setting a job's documents with Typst.
//!
//! Each document compiles in a [`Sandbox`]: a Typst `World` that serves the
//! document's sources and data, the job's assets and the bundled fonts, and
//! nothing else. There is no clock, no package access, no file system and no
//! network, so the same job always gives the same bytes.
//!
//! This runs in the render child process ([`crate::worker`]), which the
//! server limits in memory and time.

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};
use typst::diag::{FileError, FileResult, PackageError, Severity, SourceDiagnostic};
use typst::foundations::{Bytes, Datetime, Duration, Smart};
use typst::syntax::{FileId, RootedPath, Source, VirtualPath, VirtualRoot};
use typst::text::{Font, FontBook};
use typst::utils::{LazyHash, Scalar};
use typst::{Library, LibraryExt, World, WorldExt};
use typst_layout::PagedDocument;

use crate::job::{Job, Output, is_font};
use crate::merge::{self, MergeState};

/// The fonts every document can use. Typst names their families
/// "IBM Plex Sans", "IBM Plex Sans SmBld" (the SemiBold file is a family of
/// its own) and "IBM Plex Mono".
pub const FONTS: &[&[u8]] = &[
    include_bytes!("../fonts/IBMPlexSans-Regular.ttf"),
    include_bytes!("../fonts/IBMPlexSans-SemiBold.ttf"),
    include_bytes!("../fonts/IBMPlexMono-Regular.ttf"),
];

/// What a PDF says made it.
pub const CREATOR: &str = "attricat-render";

/// The most pixels a PNG may have: 300 ppi on a page of about A0.
const MAX_PIXELS: u64 = 160_000_000;

/// Why a job did not render.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// Typst could not compile a document.
    SourceError,
    /// A memory, time, page or size limit was reached.
    LimitExceeded,
    /// Anything else.
    Internal,
}

impl ErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            ErrorCode::SourceError => "source_error",
            ErrorCode::LimitExceeded => "limit_exceeded",
            ErrorCode::Internal => "internal",
        }
    }
}

/// A failed render, as the protocol reports it.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct RenderError {
    pub code: ErrorCode,
    pub message: String,
    /// The 0-based index of the document the error is in.
    pub document: Option<usize>,
    /// 1-based, when Typst points into a source file.
    pub line: Option<usize>,
    /// 1-based, in characters, when Typst points into a source file.
    pub column: Option<usize>,
}

impl RenderError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            document: None,
            line: None,
            column: None,
        }
    }

    pub fn limit(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::LimitExceeded, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Internal, message)
    }

    fn in_document(mut self, index: usize) -> Self {
        self.document = Some(index);
        self
    }
}

/// The limits a render checks itself; memory and time are the process's.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub max_pages: usize,
    pub max_output_bytes: usize,
}

/// A finished render.
#[derive(Debug)]
pub struct Rendered {
    pub bytes: Vec<u8>,
    /// The PDF's pages, or for a PNG the pages of the document it is from.
    pub pages: usize,
}

/// What every document of a job shares: the library, the fonts and the
/// assets.
pub struct Shared {
    library: LazyHash<Library>,
    book: LazyHash<FontBook>,
    fonts: Vec<Font>,
    assets: HashMap<String, Bytes>,
}

impl Shared {
    /// The bundled fonts, then the assets' fonts in path order.
    pub fn new(assets: &BTreeMap<String, Vec<u8>>) -> Self {
        let mut fonts: Vec<Font> = FONTS
            .iter()
            .flat_map(|data| Font::iter(Bytes::new(*data)))
            .collect();
        let assets: HashMap<String, Bytes> = assets
            .iter()
            .map(|(path, data)| (path.clone(), Bytes::new(data.clone())))
            .collect();
        let mut font_paths: Vec<&String> = assets.keys().filter(|path| is_font(path)).collect();
        font_paths.sort();
        for path in font_paths {
            fonts.extend(Font::iter(assets[path].clone()));
        }
        Self {
            library: LazyHash::new(Library::default()),
            book: LazyHash::new(FontBook::from_fonts(&fonts)),
            fonts,
            assets,
        }
    }
}

/// The files one document may read.
struct Sandbox<'a> {
    shared: &'a Shared,
    main: FileId,
    sources: HashMap<String, Source>,
    data: HashMap<String, Bytes>,
}

fn file_id(path: &str) -> Result<FileId, String> {
    let path = VirtualPath::new(path).map_err(|error| format!("{error:?}"))?;
    Ok(FileId::new(RootedPath::new(VirtualRoot::Project, path)))
}

impl<'a> Sandbox<'a> {
    fn new(
        shared: &'a Shared,
        main: &str,
        files: &BTreeMap<String, String>,
        data: &BTreeMap<String, String>,
    ) -> Result<Self, String> {
        let mut sources = HashMap::new();
        for (path, text) in files {
            sources.insert(path.clone(), Source::new(file_id(path)?, text.clone()));
        }
        Ok(Self {
            shared,
            main: file_id(main)?,
            sources,
            data: data
                .iter()
                .map(|(path, text)| (path.clone(), Bytes::from_string(text.clone())))
                .collect(),
        })
    }

    /// The project path a file ID names, or the error for one outside it.
    fn path(id: FileId) -> FileResult<&'static str> {
        let rooted = id.get();
        match rooted.root() {
            VirtualRoot::Project => Ok(rooted.vpath().get_without_slash()),
            VirtualRoot::Package(_) => Err(FileError::Package(PackageError::Other(Some(
                "packages are not available in attricat-render".into(),
            )))),
        }
    }

    /// Where a diagnostic points: line and column (1-based) in one of the
    /// document's sources.
    fn locate(&self, error: &SourceDiagnostic) -> Option<(usize, usize)> {
        let id = error.span.id()?;
        let path = Self::path(id).ok()?;
        let source = self.sources.get(path)?;
        let range = self.range(error.span)?;
        let (line, column) = source.lines().byte_to_line_column(range.start)?;
        Some((line + 1, column + 1))
    }
}

impl World for Sandbox<'_> {
    fn library(&self) -> &LazyHash<Library> {
        &self.shared.library
    }
    fn book(&self) -> &LazyHash<FontBook> {
        &self.shared.book
    }
    fn main(&self) -> FileId {
        self.main
    }
    fn source(&self, id: FileId) -> FileResult<Source> {
        let path = Self::path(id)?;
        match self.sources.get(path) {
            Some(source) => Ok(source.clone()),
            None if self.data.contains_key(path) || self.shared.assets.contains_key(path) => {
                Err(FileError::NotSource)
            }
            None => Err(FileError::NotFound(path.into())),
        }
    }
    fn file(&self, id: FileId) -> FileResult<Bytes> {
        let path = Self::path(id)?;
        if let Some(source) = self.sources.get(path) {
            return Ok(Bytes::from_string(source.text().to_owned()));
        }
        self.data
            .get(path)
            .or_else(|| self.shared.assets.get(path))
            .cloned()
            .ok_or_else(|| FileError::NotFound(path.into()))
    }
    fn font(&self, index: usize) -> Option<Font> {
        self.shared.fonts.get(index).cloned()
    }
    fn today(&self, _offset: Option<Duration>) -> Option<Datetime> {
        None
    }
}

/// Compiles one document of a job.
fn compile(
    shared: &Shared,
    job: &Job,
    index: usize,
    pages_before: usize,
    limits: Limits,
) -> Result<PagedDocument, RenderError> {
    let document = &job.documents[index];
    let world = Sandbox::new(shared, &document.main, &document.files, &document.data)
        .map_err(|message| RenderError::internal(message).in_document(index))?;
    let result = typst::compile::<PagedDocument>(&world).output;
    let compiled = result.map_err(|errors| {
        let first = errors
            .iter()
            .find(|error| error.severity == Severity::Error)
            .or(errors.first());
        let mut error = RenderError::new(
            ErrorCode::SourceError,
            first.map_or("the document could not be compiled".into(), |error| {
                error.message.to_string()
            }),
        )
        .in_document(index);
        if let Some((line, column)) = first.and_then(|first| world.locate(first)) {
            error.line = Some(line);
            error.column = Some(column);
        }
        error
    })?;
    let pages = pages_before + compiled.pages().len();
    if pages > limits.max_pages {
        return Err(RenderError::limit(format!(
            "the output has more than {} pages",
            limits.max_pages
        ))
        .in_document(index));
    }
    Ok(compiled)
}

fn pdf(
    document: &PagedDocument,
    tagged: bool,
    index: usize,
    limits: Limits,
) -> Result<Vec<u8>, RenderError> {
    let options = typst_pdf::PdfOptions {
        creator: Smart::Custom(Some(CREATOR.into())),
        tagged,
        ..Default::default()
    };
    let bytes = typst_pdf::pdf(document, &options).map_err(|errors| {
        let message = errors
            .first()
            .map_or("the PDF could not be written".into(), |error| {
                error.message.to_string()
            });
        RenderError::new(ErrorCode::SourceError, message).in_document(index)
    })?;
    check_size(bytes.len(), limits)?;
    Ok(bytes)
}

fn check_size(bytes: usize, limits: Limits) -> Result<(), RenderError> {
    if bytes > limits.max_output_bytes {
        return Err(RenderError::limit(format!(
            "the output is larger than {} bytes",
            limits.max_output_bytes
        )));
    }
    Ok(())
}

/// Renders a checked job.
pub fn run(job: &Job, limits: Limits) -> Result<Rendered, RenderError> {
    let shared = Shared::new(&job.assets);
    match &job.output {
        Output::Png { page, ppi } => {
            let document = compile(&shared, job, 0, 0, limits)?;
            let count = document.pages().len();
            let Some(chosen) = document.pages().get(*page as usize - 1) else {
                return Err(RenderError::new(
                    ErrorCode::SourceError,
                    format!("page {page} was asked for, but the document has {count} pages"),
                )
                .in_document(0));
            };
            let pixel_per_pt = f64::from(*ppi) / 72.0;
            let size = chosen.frame.size();
            let pixels = (size.x.to_pt() * pixel_per_pt).ceil().max(1.0)
                * (size.y.to_pt() * pixel_per_pt).ceil().max(1.0);
            if !pixels.is_finite() || pixels > MAX_PIXELS as f64 {
                return Err(RenderError::limit(format!(
                    "the page is too large to render at {ppi} ppi"
                ))
                .in_document(0));
            }
            let options = typst_render::RenderOptions {
                pixel_per_pt: Scalar::new(pixel_per_pt),
                render_bleed: false,
            };
            let pixmap = typst_render::render(chosen, &options);
            let bytes = pixmap
                .encode_png()
                .map_err(|error| RenderError::internal(format!("PNG encoding failed: {error}")))?;
            check_size(bytes.len(), limits)?;
            Ok(Rendered {
                bytes,
                pages: count,
            })
        }
        Output::Pdf { tagged, .. } if job.documents.len() == 1 => {
            let document = compile(&shared, job, 0, 0, limits)?;
            let pages = document.pages().len();
            let bytes = pdf(&document, *tagged, 0, limits)?;
            Ok(Rendered { bytes, pages })
        }
        Output::Pdf { title, .. } => {
            let mut bytes = Vec::new();
            let mut state = MergeState::default();
            for index in 0..job.documents.len() {
                let document = compile(&shared, job, index, state.page_count(), limits)?;
                let part = pdf(&document, false, index, limits)?;
                drop(document);
                let (piece, next) = merge::append(&state, &part)
                    .map_err(|message| RenderError::internal(message).in_document(index))?;
                bytes.extend_from_slice(&piece);
                check_size(bytes.len(), limits)?;
                state = next;
                // Each document stands alone: forget what compiling it cached.
                typst::comemo::evict(0);
            }
            bytes.extend_from_slice(&merge::finish(&state, title.as_deref()));
            check_size(bytes.len(), limits)?;
            Ok(Rendered {
                bytes,
                pages: state.page_count(),
            })
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;

    pub const LIMITS: Limits = Limits {
        max_pages: 500,
        max_output_bytes: 64 << 20,
    };

    pub fn job(documents: &[&str], output: serde_json::Value) -> Job {
        let documents: Vec<_> = documents
            .iter()
            .map(|text| json!({ "source": { "main": "main.typ", "files": { "main.typ": text } } }))
            .collect();
        let body = json!({ "documents": documents, "output": output });
        Job::parse(&serde_json::to_vec(&body).unwrap()).unwrap()
    }

    /// One document's PDF, untagged, as merging takes it.
    pub fn part(source: &str) -> Vec<u8> {
        run(
            &job(&[source], json!({ "format": "pdf", "tagged": false })),
            LIMITS,
        )
        .unwrap()
        .bytes
    }

    fn error(source: &str) -> RenderError {
        run(&job(&[source], json!({ "format": "pdf" })), LIMITS).unwrap_err()
    }

    #[test]
    fn a_document_is_a_stable_pdf() {
        let source =
            "#set document(title: \"T\")\n#set text(font: \"IBM Plex Sans\")\nHello *world* `code`";
        let first = run(&job(&[source], json!({ "format": "pdf" })), LIMITS).unwrap();
        assert!(first.bytes.starts_with(b"%PDF-"));
        assert_eq!(first.pages, 1);
        let again = run(&job(&[source], json!({ "format": "pdf" })), LIMITS).unwrap();
        assert_eq!(first.bytes, again.bytes);
        let text = String::from_utf8_lossy(&first.bytes);
        assert!(text.contains("attricat-render"));
    }

    #[test]
    fn the_bundled_families_are_named_as_documented() {
        let shared = Shared::new(&BTreeMap::new());
        let mut families: Vec<&str> = shared.book.families().map(|(family, _)| family).collect();
        families.sort();
        assert_eq!(
            families,
            ["IBM Plex Mono", "IBM Plex Sans", "IBM Plex Sans SmBld"]
        );
    }

    #[test]
    fn data_sources_and_assets_are_served() {
        let body = json!({
            "documents": [{
                "source": { "main": "main.typ", "files": {
                    "main.typ": "#import \"lib/part.typ\": greet\n#let v = json(\"values.json\")\n#greet(v.name) #read(\"note.txt\")",
                    "lib/part.typ": "#let greet(name) = [Hello #name]"
                } },
                "data": { "values.json": { "name": "Ada" } }
            }],
            "assets": { "note.txt": "bm90ZQ==" },
            "output": { "format": "pdf" }
        });
        let job = Job::parse(&serde_json::to_vec(&body).unwrap()).unwrap();
        assert_eq!(run(&job, LIMITS).unwrap().pages, 1);
    }

    #[test]
    fn syntax_errors_point_at_line_and_column() {
        let error = error("Hello\n\n  #let x = (");
        assert_eq!(error.code, ErrorCode::SourceError);
        assert_eq!(error.document, Some(0));
        assert_eq!(error.line, Some(3));
        assert!(error.column.is_some());
    }

    #[test]
    fn packages_files_and_the_clock_are_out_of_reach() {
        let error = error("#import \"@preview/x:0.1.0\": *");
        assert_eq!(error.code, ErrorCode::SourceError);
        assert!(error.message.contains("package"), "{}", error.message);
        assert_eq!((error.line, error.column), (Some(1), Some(9)));
        assert_eq!(error_code("#read(\"/etc/passwd\")"), ErrorCode::SourceError);
        assert_eq!(error_code("#read(\"../x\")"), ErrorCode::SourceError);
        assert_eq!(
            error_code("#datetime.today().display()"),
            ErrorCode::SourceError
        );
    }

    fn error_code(source: &str) -> ErrorCode {
        error(source).code
    }

    #[test]
    fn too_many_pages_exceed_the_limit() {
        let limits = Limits {
            max_pages: 2,
            ..LIMITS
        };
        let source = "a #pagebreak() b #pagebreak() c";
        let error = run(&job(&[source], json!({ "format": "pdf" })), limits).unwrap_err();
        assert_eq!(error.code, ErrorCode::LimitExceeded);
        let merged = job(&["a #pagebreak() b", "c"], json!({ "format": "pdf" }));
        assert_eq!(
            run(&merged, limits).unwrap_err().code,
            ErrorCode::LimitExceeded
        );
        let small = Limits {
            max_output_bytes: 100,
            ..LIMITS
        };
        let error = run(&job(&["a"], json!({ "format": "pdf" })), small).unwrap_err();
        assert_eq!(error.code, ErrorCode::LimitExceeded);
    }

    #[test]
    fn a_png_page_is_rendered() {
        let png = job(
            &["#set page(width: 72pt, height: 36pt)\na #pagebreak() b"],
            json!({ "format": "png" }),
        );
        let mut png = png;
        png.output = Output::Png { page: 2, ppi: 144 };
        let rendered = run(&png, LIMITS).unwrap();
        assert!(rendered.bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert_eq!(rendered.pages, 2);
        // 72pt by 36pt at 144 ppi.
        assert_eq!(&rendered.bytes[16..24], &[0, 0, 0, 144, 0, 0, 0, 72]);
        png.output = Output::Png { page: 3, ppi: 144 };
        assert_eq!(run(&png, LIMITS).unwrap_err().code, ErrorCode::SourceError);
    }
}
