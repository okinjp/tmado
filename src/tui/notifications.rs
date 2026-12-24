use std::time::{Duration, Instant};

#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum NotificationLevel {
    Info = 0,
    Success = 1,
    Warning = 2,
    Error = 3,
}

impl NotificationLevel {
    pub fn label(self) -> &'static str {
        match self {
            NotificationLevel::Info => "Info",
            NotificationLevel::Success => "OK",
            NotificationLevel::Warning => "Warn",
            NotificationLevel::Error => "Err",
        }
    }

    pub fn default_ttl(self) -> Option<Duration> {
        match self {
            NotificationLevel::Error => None,
            NotificationLevel::Warning | NotificationLevel::Success => Some(Duration::from_secs(6)),
            NotificationLevel::Info => Some(Duration::from_secs(4)),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Notification {
    pub level: NotificationLevel,
    pub message: String,
    pub expires_at: Option<Instant>,
    pub dismissible: bool,
}

#[derive(Clone, Debug, Default)]
pub struct NotificationCenter {
    active: Option<Notification>,
}

impl NotificationCenter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn current(&self) -> Option<&Notification> {
        self.active.as_ref()
    }

    #[cfg(test)]
    pub fn current_message(&self) -> Option<&str> {
        self.active.as_ref().map(|n| n.message.as_str())
    }

    #[cfg(test)]
    pub fn is_error(&self) -> bool {
        self.active
            .as_ref()
            .map(|n| n.level == NotificationLevel::Error)
            .unwrap_or(false)
    }

    pub fn push(&mut self, level: NotificationLevel, message: impl Into<String>) {
        let ttl = level.default_ttl();
        self.push_at(level, message, Instant::now(), ttl);
    }

    #[cfg(test)]
    pub fn push_with_ttl(
        &mut self,
        level: NotificationLevel,
        message: impl Into<String>,
        ttl: Option<Duration>,
    ) {
        self.push_at(level, message, Instant::now(), ttl);
    }

    pub fn push_at(
        &mut self,
        level: NotificationLevel,
        message: impl Into<String>,
        now: Instant,
        ttl: Option<Duration>,
    ) {
        if let Some(active) = &self.active {
            if active.level > level {
                log::debug!(
                    "Dropping {:?} notification while higher-level {:?} is active: {}",
                    level,
                    active.level,
                    message.into()
                );
                return;
            }
        }
        self.active = Some(Notification {
            level,
            message: message.into(),
            expires_at: ttl.map(|d| now + d),
            dismissible: true,
        });
    }

    pub fn expire_at(&mut self, now: Instant) -> bool {
        let expired = self
            .active
            .as_ref()
            .and_then(|n| n.expires_at)
            .map(|expires| now >= expires)
            .unwrap_or(false);
        if expired {
            self.active = None;
        }
        expired
    }

    pub fn expire(&mut self) -> bool {
        self.expire_at(Instant::now())
    }

    pub fn dismiss_all(&mut self) -> bool {
        self.active.take().is_some()
    }

    pub fn next_deadline(&self, now: Instant) -> Option<Duration> {
        self.active
            .as_ref()
            .and_then(|n| n.expires_at)
            .map(|expires| expires.saturating_duration_since(now))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_notification_priorities_and_ttl() {
        let now = Instant::now();
        let mut center = NotificationCenter::new();
        center.push_at(
            NotificationLevel::Info,
            "info",
            now,
            Some(Duration::from_secs(4)),
        );
        assert_eq!(center.current_message(), Some("info"));
        center.push_at(NotificationLevel::Error, "error", now, None);
        assert_eq!(center.current_message(), Some("error"));
        assert!(center.is_error());
        // Lower-priority notification is dropped while an error is active.
        center.push_at(
            NotificationLevel::Success,
            "ok",
            now,
            Some(Duration::from_secs(4)),
        );
        assert_eq!(center.current_message(), Some("error"));
        // Error does not auto-expire.
        assert!(!center.expire_at(now + Duration::from_secs(3600)));
        assert_eq!(center.current_message(), Some("error"));
        center.push_at(NotificationLevel::Error, "new error", now, None);
        assert_eq!(center.current_message(), Some("new error"));
        assert_eq!(center.dismiss_all(), true);
        assert!(center.current().is_none());
    }

    #[test]
    fn test_notification_labels_and_equal_success_warning_ttl() {
        assert_eq!(NotificationLevel::Info.label(), "Info");
        assert_eq!(NotificationLevel::Success.label(), "OK");
        assert_eq!(NotificationLevel::Warning.label(), "Warn");
        assert_eq!(NotificationLevel::Error.label(), "Err");
        assert_eq!(
            NotificationLevel::Success.default_ttl(),
            NotificationLevel::Warning.default_ttl()
        );
        assert_eq!(
            NotificationLevel::Success.default_ttl(),
            Some(Duration::from_secs(6))
        );
        assert_eq!(
            NotificationLevel::Info.default_ttl(),
            Some(Duration::from_secs(4))
        );
        assert_eq!(NotificationLevel::Error.default_ttl(), None);
    }

    #[test]
    fn test_notification_expiry_and_deadline() {
        let now = Instant::now();
        let mut center = NotificationCenter::new();
        center.push_at(
            NotificationLevel::Warning,
            "warn",
            now,
            Some(Duration::from_secs(6)),
        );
        assert_eq!(center.next_deadline(now), Some(Duration::from_secs(6)));
        assert!(!center.expire_at(now + Duration::from_secs(5)));
        assert!(center.expire_at(now + Duration::from_secs(6)));
        assert!(center.current().is_none());
        assert_eq!(center.next_deadline(now), None);
        center.push_with_ttl(
            NotificationLevel::Info,
            "temporary",
            Some(Duration::from_millis(1)),
        );
        assert_eq!(center.current_message(), Some("temporary"));
    }
}
