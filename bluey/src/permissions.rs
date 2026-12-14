//! Android runtime permission types. The host chooses when to request access.

use crate::{Error, Result};

/// Permissions supported by the optional Android prompt helper.
/// The values are bit flags shared with BlePermissions.java.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(i32)]
pub enum AndroidPermission {
    BluetoothScan = 1,
    BluetoothConnect = 2,
    CoarseLocation = 4,
    FineLocation = 8,
}

/// The current grant and Android's advice about showing a rationale.
/// A false rationale flag can mean either a first request or a prior denial.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PermissionStatus {
    Granted,
    NotGranted { should_show_rationale: bool },
}

impl AndroidPermission {
    pub(crate) const ALL: [Self; 4] = [
        Self::BluetoothScan,
        Self::BluetoothConnect,
        Self::CoarseLocation,
        Self::FineLocation,
    ];

    pub(crate) fn request_mask(permissions: &[Self]) -> Result<i32> {
        let mask = permissions.iter().fold(0, |mask, &p| mask | p as i32);
        if mask == 0
            || (permissions.contains(&Self::FineLocation)
                && !permissions.contains(&Self::CoarseLocation))
        {
            return Err(Error::InvalidPermissionRequest);
        }
        Ok(mask)
    }

    pub(crate) fn status(self, state: i32) -> PermissionStatus {
        let bit = self as i32;
        if state & bit != 0 {
            PermissionStatus::Granted
        } else {
            PermissionStatus::NotGranted {
                should_show_rationale: state & (bit << 8) != 0,
            }
        }
    }

    pub(crate) fn statuses(mask: i32, state: i32) -> Vec<(Self, PermissionStatus)> {
        Self::ALL
            .into_iter()
            .filter(|&p| mask & p as i32 != 0)
            .map(|p| (p, p.status(state)))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::{AndroidPermission::*, *};

    #[test]
    fn reports_each_requested_grant_and_rationale_independently() {
        let mask =
            AndroidPermission::request_mask(&[BluetoothConnect, BluetoothScan, BluetoothScan])
                .unwrap();
        let state = BluetoothConnect as i32 | ((BluetoothScan as i32) << 8);
        assert_eq!(
            AndroidPermission::statuses(mask, state),
            vec![
                (
                    BluetoothScan,
                    PermissionStatus::NotGranted {
                        should_show_rationale: true
                    }
                ),
                (BluetoothConnect, PermissionStatus::Granted),
            ]
        );
        assert_eq!(
            FineLocation.status(state),
            PermissionStatus::NotGranted {
                should_show_rationale: false
            }
        );
    }

    #[test]
    fn rejects_empty_and_fine_only_requests() {
        assert!(AndroidPermission::request_mask(&[]).is_err());
        assert!(AndroidPermission::request_mask(&[FineLocation]).is_err());
        assert!(AndroidPermission::request_mask(&[CoarseLocation, FineLocation]).is_ok());
    }
}
