//! A render job as a client sends it: the documents to set, the files they
//! share and the output wanted. [`Job::parse`] reads and checks a request
//! body; anything it refuses is answered with 400 `invalid_request`.

use std::collections::BTreeMap;

use base64::Engine as _;
use serde::Deserialize;

/// The most documents one job may set.
pub const MAX_DOCUMENTS: usize = 500;
/// The highest resolution a PNG may be rendered at.
pub const MAX_PPI: u32 = 300;
/// The longest path a file may have, in bytes.
pub const MAX_PATH: usize = 512;

/// A job body, as sent.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Body {
    documents: Vec<DocumentBody>,
    #[serde(default)]
    assets: BTreeMap<String, String>,
    output: OutputBody,
    #[serde(default)]
    png: Option<PngBody>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DocumentBody {
    source: SourceBody,
    #[serde(default)]
    data: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SourceBody {
    main: String,
    files: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OutputBody {
    format: Format,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    tagged: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PngBody {
    #[serde(default)]
    page: Option<u32>,
    #[serde(default)]
    ppi: Option<u32>,
}

/// The output format.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    Pdf,
    Png,
}

impl Format {
    pub fn media_type(self) -> &'static str {
        match self {
            Format::Pdf => "application/pdf",
            Format::Png => "image/png",
        }
    }
}

/// A checked job, with its assets decoded.
#[derive(Debug)]
pub struct Job {
    pub documents: Vec<Document>,
    /// Binary files every document can read, by path.
    pub assets: BTreeMap<String, Vec<u8>>,
    pub output: Output,
}

/// One document: compiled on its own.
#[derive(Debug)]
pub struct Document {
    /// The path of the Typst file compilation starts from.
    pub main: String,
    /// Typst sources, by path.
    pub files: BTreeMap<String, String>,
    /// JSON files, by path, as their text.
    pub data: BTreeMap<String, String>,
}

#[derive(Debug, PartialEq)]
pub enum Output {
    Pdf {
        /// The merged file's title, when there are several documents.
        title: Option<String>,
        /// Whether a single document's PDF is tagged. Default true.
        tagged: bool,
    },
    Png {
        /// The 1-based page to render.
        page: u32,
        /// Pixels per inch.
        ppi: u32,
    },
}

impl Output {
    pub fn format(&self) -> Format {
        match self {
            Output::Pdf { .. } => Format::Pdf,
            Output::Png { .. } => Format::Png,
        }
    }
}

/// Whether a file path is one a request may name: relative, `/`-separated,
/// with no empty, `.` or `..` segments and no backslashes.
pub fn valid_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= MAX_PATH
        && !path.starts_with('/')
        && !path.contains('\\')
        && !path.contains('\0')
        && path
            .split('/')
            .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
}

/// Whether an asset's path names a font file.
pub fn is_font(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    [".ttf", ".otf", ".ttc", ".otc"]
        .iter()
        .any(|extension| lower.ends_with(extension))
}

fn check_path(path: &str, what: &str) -> Result<(), String> {
    if valid_path(path) {
        Ok(())
    } else {
        Err(format!(
            "{what} path {path:?} is not a relative path of `/`-separated names (no `..`, `.`, empty names, leading `/` or `\\`)"
        ))
    }
}

impl Job {
    /// Reads and checks a request body.
    pub fn parse(body: &[u8]) -> Result<Job, String> {
        let body: Body = serde_json::from_slice(body).map_err(|error| error.to_string())?;
        let count = body.documents.len();
        if count == 0 || count > MAX_DOCUMENTS {
            return Err(format!(
                "documents must hold 1 to {MAX_DOCUMENTS} entries, not {count}"
            ));
        }

        let mut assets = BTreeMap::new();
        for (path, encoded) in body.assets {
            check_path(&path, "asset")?;
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(encoded.as_bytes())
                .map_err(|error| format!("asset {path:?} is not valid base64: {error}"))?;
            assets.insert(path, bytes);
        }

        let mut documents = Vec::with_capacity(count);
        for (index, document) in body.documents.into_iter().enumerate() {
            let at = |message: String| format!("documents[{index}]: {message}");
            let SourceBody { main, files } = document.source;
            for path in files.keys() {
                check_path(path, "source").map_err(at)?;
                if assets.contains_key(path) {
                    return Err(at(format!("{path:?} is both a source and an asset")));
                }
            }
            check_path(&main, "main").map_err(at)?;
            if !files.contains_key(&main) {
                return Err(at(format!("main file {main:?} is not among the files")));
            }
            let mut data = BTreeMap::new();
            for (path, value) in document.data {
                check_path(&path, "data").map_err(at)?;
                if files.contains_key(&path) || assets.contains_key(&path) {
                    return Err(at(format!(
                        "{path:?} is data and also a source or an asset"
                    )));
                }
                let text = serde_json::to_string(&value).map_err(|error| at(error.to_string()))?;
                data.insert(path, text);
            }
            documents.push(Document { main, files, data });
        }

        let output = match body.output.format {
            Format::Pdf => Output::Pdf {
                title: body.output.title,
                tagged: body.output.tagged.unwrap_or(true),
            },
            Format::Png => {
                if documents.len() != 1 {
                    return Err(format!(
                        "png output needs exactly one document, not {}",
                        documents.len()
                    ));
                }
                let png = body.png.unwrap_or(PngBody {
                    page: None,
                    ppi: None,
                });
                let page = png.page.unwrap_or(1);
                let ppi = png.ppi.unwrap_or(144);
                if page == 0 {
                    return Err("png.page is 1-based and must be at least 1".into());
                }
                if ppi == 0 || ppi > MAX_PPI {
                    return Err(format!("png.ppi must be 1 to {MAX_PPI}, not {ppi}"));
                }
                Output::Png { page, ppi }
            }
        };

        Ok(Job {
            documents,
            assets,
            output,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn body(value: serde_json::Value) -> Vec<u8> {
        serde_json::to_vec(&value).unwrap()
    }

    fn one(output: serde_json::Value) -> serde_json::Value {
        json!({
            "documents": [{ "source": { "main": "main.typ", "files": { "main.typ": "Hi" } } }],
            "output": output,
        })
    }

    #[test]
    fn paths_are_relative_and_plain() {
        for good in ["main.typ", "a/b.typ", "fonts/Brand.otf", ".hidden", "a..b"] {
            assert!(valid_path(good), "{good}");
        }
        for bad in [
            "",
            "/main.typ",
            "../x",
            "a/../b",
            "a/./b",
            "./a",
            "a//b",
            "a/",
            "a\\b",
            "C:\\x",
            "a\0b",
        ] {
            assert!(!valid_path(bad), "{bad:?}");
        }
        assert!(!valid_path(&"a".repeat(MAX_PATH + 1)));
    }

    #[test]
    fn a_minimal_job_reads_with_defaults() {
        let job = Job::parse(&body(one(json!({ "format": "pdf" })))).unwrap();
        assert_eq!(
            job.output,
            Output::Pdf {
                title: None,
                tagged: true
            }
        );
        let job = Job::parse(&body(one(json!({ "format": "png" })))).unwrap();
        assert_eq!(job.output, Output::Png { page: 1, ppi: 144 });
    }

    #[test]
    fn data_and_assets_are_decoded() {
        let job = Job::parse(&body(json!({
            "documents": [{
                "source": { "main": "main.typ", "files": { "main.typ": "x" } },
                "data": { "values.json": { "b": 1, "a": [true, null] } }
            }],
            "assets": { "logo.png": "AAEC", "fonts/Brand.otf": "" },
            "output": { "format": "pdf", "title": "T", "tagged": false }
        })))
        .unwrap();
        assert_eq!(
            job.documents[0].data["values.json"],
            r#"{"a":[true,null],"b":1}"#
        );
        assert_eq!(job.assets["logo.png"], [0, 1, 2]);
        assert!(is_font("fonts/Brand.otf") && is_font("X.TTC") && !is_font("logo.png"));
    }

    #[test]
    fn unknown_fields_are_refused() {
        let mut value = one(json!({ "format": "pdf" }));
        value["extra"] = json!(1);
        assert!(Job::parse(&body(value)).unwrap_err().contains("extra"));
        assert!(Job::parse(&body(one(json!({ "format": "pdf", "colour": "red" })))).is_err());
        assert!(Job::parse(&body(one(json!({ "format": "svg" })))).is_err());
        assert!(Job::parse(b"not json").is_err());
    }

    #[test]
    fn sizes_and_formats_are_checked() {
        let none = json!({ "documents": [], "output": { "format": "pdf" } });
        assert!(Job::parse(&body(none)).unwrap_err().contains("1 to 500"));
        let document = json!({ "source": { "main": "m.typ", "files": { "m.typ": "" } } });
        let many =
            json!({ "documents": vec![document.clone(); 501], "output": { "format": "pdf" } });
        assert!(Job::parse(&body(many)).is_err());
        let most =
            json!({ "documents": vec![document.clone(); 500], "output": { "format": "pdf" } });
        assert!(Job::parse(&body(most)).is_ok());
        let two_png =
            json!({ "documents": [document.clone(), document], "output": { "format": "png" } });
        assert!(
            Job::parse(&body(two_png))
                .unwrap_err()
                .contains("exactly one")
        );
        let mut value = one(json!({ "format": "png" }));
        value["png"] = json!({ "ppi": 301 });
        assert!(Job::parse(&body(value.clone())).is_err());
        value["png"] = json!({ "ppi": 300, "page": 0 });
        assert!(Job::parse(&body(value.clone())).is_err());
        value["png"] = json!({ "ppi": 300, "page": 2 });
        assert_eq!(
            Job::parse(&body(value)).unwrap().output,
            Output::Png { page: 2, ppi: 300 }
        );
    }

    #[test]
    fn bad_paths_and_missing_main_are_refused() {
        let job = |main: &str, file: &str| {
            body(json!({
                "documents": [{ "source": { "main": main, "files": { file: "x" } } }],
                "output": { "format": "pdf" }
            }))
        };
        assert!(Job::parse(&job("main.typ", "main.typ")).is_ok());
        assert!(Job::parse(&job("main.typ", "other.typ")).is_err());
        assert!(Job::parse(&job("../main.typ", "../main.typ")).is_err());
        assert!(Job::parse(&job("/main.typ", "/main.typ")).is_err());
        let asset = body(json!({
            "documents": [{ "source": { "main": "m.typ", "files": { "m.typ": "x" } } }],
            "assets": { "../etc/passwd": "" },
            "output": { "format": "pdf" }
        }));
        assert!(Job::parse(&asset).is_err());
        let not_base64 = body(json!({
            "documents": [{ "source": { "main": "m.typ", "files": { "m.typ": "x" } } }],
            "assets": { "a.png": "!!" },
            "output": { "format": "pdf" }
        }));
        assert!(Job::parse(&not_base64).unwrap_err().contains("base64"));
    }
}
