//! Secrets tied to the address they are sent to.
//!
//! Plugins and other programs can edit `settings.json`, so an address in it
//! is no proof that the user chose it. The secret store keeps each such
//! secret with the address it was entered for ([`bind`]), and [`get`] gives
//! it for no other.

use stencil_platform::HostError;

/// What the store keeps: `secret` with the address `to` it was entered for.
pub fn bind(to: &str, secret: &str) -> String {
	format!("{to}\n{secret}")
}

/// The address and the secret [`bind`] put together, `None` for a secret
/// saved without one.
pub fn unbind(saved: &[u8]) -> Option<(&str, &str)> {
	std::str::from_utf8(saved).ok()?.split_once('\n')
}

/// The secret saved in `account` for `to`, `None` when there is none or it
/// was entered for another address. May block on the keychain.
///
/// # Errors
/// The store cannot be read.
pub fn get(account: &str, to: &str) -> Result<Option<String>, HostError> {
	let Some(saved) = stencil_secrets::secrets().get(account)? else {
		return Ok(None);
	};
	if let Some((at, secret)) = unbind(&saved)
		&& at == to
	{
		return Ok(Some(secret.to_owned()));
	}
	tracing::warn!(account, "the saved secret was not entered for this address");
	Ok(None)
}
