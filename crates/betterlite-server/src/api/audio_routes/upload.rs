use betterlite_openai::api::audio_file_input::{AudioStream, AuthorizedAudioFiles};
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
pub(crate) struct NamedUpload {
    filename: String,
    content: Vec<u8>,
    closes: Arc<AtomicUsize>,
    closed: bool,
}
impl NamedUpload {
    pub(crate) const fn new(filename: String, content: Vec<u8>, closes: Arc<AtomicUsize>) -> Self {
        Self {
            filename,
            content,
            closes,
            closed: false,
        }
    }
    pub(crate) fn close(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        self.closes.fetch_add(1, Ordering::SeqCst);
    }
}
impl AudioStream for NamedUpload {
    fn name(&self) -> Option<&str> {
        Some(self.filename.as_str())
    }
    fn read(&mut self) -> io::Result<Option<Vec<u8>>> {
        Ok(Some(self.content.clone()))
    }
    fn tell(&mut self) -> Option<io::Result<u64>> {
        None
    }
    fn seek(&mut self, _position: u64) -> Option<io::Result<()>> {
        None
    }
}
pub(crate) struct NoFiles;
impl AuthorizedAudioFiles for NoFiles {
    fn read(&self, _path: &Path) -> io::Result<Vec<u8>> {
        Err(io::Error::other("the audio upload is read from memory"))
    }
    fn open(&self, _path: &Path) -> io::Result<Box<dyn io::Read + Send>> {
        Err(io::Error::other("the audio upload is read from memory"))
    }
}
