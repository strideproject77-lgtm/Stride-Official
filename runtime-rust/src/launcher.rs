// SPDX-License-Identifier: MIT

pub struct LaunchReport {
    pub success: bool,
    pub message: String,
}

impl LaunchReport {
    pub fn new(success: bool, message: impl Into<String>) -> Self {
        Self {
            success,
            message: message.into(),
        }
    }
}
