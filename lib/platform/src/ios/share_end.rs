//! Which calls of the share sheet's completion handler (`share`) end the
//! share. It stands apart from the sheet, which needs `UIKit`, so that it is
//! tested everywhere.

use crate::Event;

/// The event for a call with the picked `activity`'s type and whether it
/// `completed`. `None` for an activity the user canceled or that failed: the
/// sheet can stay up and share the same items again, then calls once more
/// when an activity completes or, without one, when it is dismissed. If the
/// sheet closed with the activity, no call and so no event follows.
pub fn event(activity: Option<String>, completed: bool) -> Option<Event> {
	(completed || activity.is_none()).then_some(Event::ShareFinished(activity))
}

#[cfg(test)]
mod tests {
	use super::*;

	const SAVE: &str = "com.apple.DocumentManagerUICore.SaveToFiles";
	const AIR_DROP: &str = "com.apple.UIKit.activity.AirDrop";

	/// What the app hears of a sheet whose handler got `calls`: per share
	/// that ended, the service.
	fn heard(calls: &[(Option<&str>, bool)]) -> Vec<Option<String>> {
		calls
			.iter()
			.filter_map(|&(activity, completed)| event(activity.map(str::to_owned), completed))
			.map(|event| match event {
				Event::ShareFinished(service) => service,
				_ => panic!("not the end of a share"),
			})
			.collect()
	}

	#[test]
	fn a_canceled_activity_leaves_the_share_to_the_next_one() {
		assert_eq!(heard(&[(Some(SAVE), false)]), [], "the sheet can still be up");
		assert_eq!(heard(&[(Some(SAVE), false), (Some(AIR_DROP), true)]), [Some(
			AIR_DROP.to_owned()
		)]);
	}

	#[test]
	fn dismissing_the_sheet_ends_the_share_without_a_service() {
		assert_eq!(heard(&[(None, false)]), [None]);
		assert_eq!(heard(&[(Some(SAVE), false), (None, false)]), [None]);
	}
}
