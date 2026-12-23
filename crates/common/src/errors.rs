use eyre::Result;

/// Initialise color-eyre for nice error reporting.
pub fn setup_error_handling() -> Result<()> {
    color_eyre::install().map_err(|e| eyre::eyre!("Failed to install color-eyre: {}", e))?;
    Ok(())
}

/// Every message along `error`'s chain of causes, for errors that keep what
/// went wrong in a source rather than in the top-level message.
pub fn causes(error: &(dyn std::error::Error + 'static)) -> String {
    std::iter::successors(Some(error), |e| e.source())
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(": ")
}
