//! attricat-render: an HTTP service that sets Typst documents as PDF or PNG
//! for Attricat extensions, which cannot bundle Typst themselves.
//!
//! - [`job`]: the request body and its checks;
//! - [`render`]: the sandboxed Typst world and the PDF and PNG output;
//! - [`merge`]: one PDF from several documents' PDFs;
//! - [`worker`] and [`runner`]: the limited child process a render runs in;
//! - [`store`]: jobs and results on disk;
//! - [`server`]: the HTTP protocol and the render queue;
//! - [`config`]: settings from the environment.

pub mod config;
pub mod job;
pub mod merge;
pub mod render;
pub mod runner;
pub mod server;
pub mod store;
pub mod worker;
