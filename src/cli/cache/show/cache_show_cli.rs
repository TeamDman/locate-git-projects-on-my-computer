use arbitrary::Arbitrary;
use eyre::Result;
use facet::Facet;
use std::io::Write;

/// Show the cache path.
#[derive(Facet, Arbitrary, Debug, PartialEq)]
pub struct CacheShowArgs;

impl CacheShowArgs {
    /// # Errors
    ///
    /// This function does not return any errors.
    #[expect(clippy::unused_async)]
    pub async fn invoke(self) -> Result<()> {
        let mut stdout = std::io::stdout().lock();
        writeln!(stdout, "{}", crate::paths::CACHE_DIR.display())?;
        Ok(())
    }
}
