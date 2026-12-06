use crate::notifications::{
    types::{Notification, NotificationType, NotificationSubmission},
    settings::{NotificationSettings, ConsentManager},
    system::SystemNotificationHandler,
};
use anyhow::Result;
use log::{info as log_info, error as log_error, warn as log_warn};
use tauri::{AppHandle, Runtime};
use std::sync::Arc;
use tokio::sync::RwLock;

/// Central notification manager that coordinates all notification functionality
pub struct NotificationManager<R: Runtime> {
    #[allow(dead_code)] // Reserved for future functionality
    app_handle: AppHandle<R>,
    system_handler: Arc<SystemNotificationHandler<R>>,
    consent_manager: Arc<ConsentManager<R>>,
    settings: Arc<RwLock<NotificationSettings>>,
    initialized: Arc<RwLock<bool>>,
}

impl<R: Runtime> NotificationManager<R> {
    /// Create a new notification manager
    pub async fn new(app_handle: AppHandle<R>) -> Result<Self> {
        let system_handler = Arc::new(SystemNotificationHandler::new(app_handle.clone()));
        let consent_manager = Arc::new(ConsentManager::new(app_handle.clone())?);

        // Load initial settings
        let settings = consent_manager.get_settings_with_migration().await
            .unwrap_or_else(|_| NotificationSettings::default());

        let manager = Self {
            app_handle,
            system_handler,
            consent_manager,
            settings: Arc::new(RwLock::new(settings)),
            initialized: Arc::new(RwLock::new(false)),
        };

        log_info!("NotificationManager created successfully");
        Ok(manager)
    }

    /// Initialize the notification system
    pub async fn initialize(&self) -> Result<()> {
        let mut initialized = self.initialized.write().await;
        if *initialized {
            return Ok(());
        }

        log_info!("Initializing notification system...");

        // Check if this is the first launch
        if !self.consent_manager.has_consent().await {
            log_info!("First launch detected, notification consent will be requested by UI");
        }

        // Try to request system permission if not already granted
        if !self.consent_manager.has_system_permission().await {
            match self.system_handler.request_permission().await {
                Ok(granted) => {
                    self.consent_manager.set_system_permission(granted).await?;
                    if granted {
                        log_info!("System notification permission granted");
                    } else {
                        log_warn!("System notification permission was not granted");
                    }
                }
                Err(e) => {
                    log_error!("Failed to request notification permission: {}", e);
                }
            }
        }

        *initialized = true;
        log_info!("Notification system initialized successfully");
        Ok(())
    }

    /// Show a notification if all conditions are met
    pub async fn show_notification(&self, notification: Notification) -> Result<()> {
        match self.submit_notification(notification).await {
            NotificationSubmission::Failed { reason } => Err(anyhow::anyhow!(reason)),
            _ => Ok(()),
        }
    }

    pub async fn submit_notification(&self, mut notification: Notification) -> NotificationSubmission {
        if !*self.initialized.read().await {
            if let Err(error) = self.initialize().await { return NotificationSubmission::Failed { reason: error.to_string() }; }
        }
        let allowed = self.should_show_notification(&notification).await;
        notification.sound &= self.settings.read().await.notification_sound;
        submit_with_transport(allowed, self.system_handler.show_notification(notification)).await
    }

    /// Show a recording started notification
    pub async fn show_recording_started(&self, meeting_name: Option<String>) -> Result<()> {
        let settings = self.settings.read().await;
        log_info!(
            "Notification settings; type=recording_started, enabled={}",
            settings.notification_preferences.show_recording_started
        );

        if !settings.notification_preferences.show_recording_started {
            log_info!("Notification skipped; type=recording_started, enabled=false");
            return Ok(());
        }

        log_info!("Notification showing; type=recording_started, enabled=true");
        let notification = Notification::recording_started(meeting_name);
        #[cfg(windows)]
        let notification = match crate::audio::recording_commands::issue_start_notification_actions(&self.app_handle).await {
            Ok((nonce, discard, tag, _)) => Notification::automatic_started_with_discard(&nonce, discard.as_deref(), &tag),
            Err(_) => notification,
        };
        self.show_notification(notification).await
    }

    /// Show a recording stopped notification
    pub async fn show_recording_stopped(&self) -> Result<()> {
        let settings = self.settings.read().await.clone();
        if !settings.notification_preferences.show_recording_stopped {
            return Ok(());
        }

        let notification = Notification::recording_stopped();
        self.show_notification(notification).await
    }

    /// Show a recording paused notification
    pub async fn show_recording_paused(&self) -> Result<()> {
        let settings = self.settings.read().await.clone();
        if !settings.notification_preferences.show_recording_paused {
            return Ok(());
        }

        let notification = Notification::recording_paused();
        self.show_notification(notification).await
    }

    /// Show a recording resumed notification
    pub async fn show_recording_resumed(&self) -> Result<()> {
        let settings = self.settings.read().await.clone();
        if !settings.notification_preferences.show_recording_resumed {
            return Ok(());
        }

        let notification = Notification::recording_resumed();
        self.show_notification(notification).await
    }

    /// Show a transcription complete notification
    pub async fn show_transcription_complete(&self, file_path: Option<String>) -> Result<()> {
        let settings = self.settings.read().await.clone();
        if !settings.notification_preferences.show_transcription_complete {
            return Ok(());
        }

        let notification = Notification::transcription_complete(file_path);
        self.show_notification(notification).await
    }

    /// Show a meeting reminder notification
    pub async fn show_meeting_reminder(&self, minutes_until: u64, meeting_title: Option<String>) -> Result<()> {
        let settings = self.settings.read().await.clone();
        if !settings.notification_preferences.show_meeting_reminders {
            return Ok(());
        }

        // Check if this reminder time is enabled
        if !settings.notification_preferences.meeting_reminder_minutes.contains(&minutes_until) {
            return Ok(());
        }

        let notification = Notification::meeting_reminder(minutes_until, meeting_title);
        self.show_notification(notification).await
    }

    /// Show a system error notification
    pub async fn show_system_error(&self, error: String) -> Result<()> {
        let settings = self.settings.read().await.clone();
        if !settings.notification_preferences.show_system_errors {
            return Ok(());
        }

        let notification = Notification::system_error(error);
        self.show_notification(notification).await
    }

    /// Show a test notification
    pub async fn show_test_notification(&self) -> Result<()> {
        let notification = Notification::test_notification();
        self.system_handler.show_notification(notification).await
    }

    /// Get current notification settings
    pub async fn get_settings(&self) -> NotificationSettings {
        self.settings.read().await.clone()
    }

    /// Update notification settings
    pub async fn update_settings(&self, new_settings: NotificationSettings) -> Result<()> {
        log_info!("📝 Updating notification settings:");
        log_info!("   show_recording_started: {}", new_settings.notification_preferences.show_recording_started);
        log_info!("   show_recording_stopped: {}", new_settings.notification_preferences.show_recording_stopped);

        // Validate settings
        crate::notifications::settings::validate_settings(&new_settings)?;

        // Save to disk
        self.consent_manager.save_settings(&new_settings).await?;
        log_info!("💾 Settings saved to disk");

        // Update in-memory settings
        let mut settings = self.settings.write().await;
        *settings = new_settings;

        log_info!("✅ Notification settings updated successfully");
        Ok(())
    }

    /// Check if Do Not Disturb is active (system or manual)
    pub async fn is_dnd_active(&self) -> Option<bool> {
        let settings = self.settings.read().await.clone();

        // Check manual DND first
        if settings.manual_dnd_mode {
            return Some(true);
        }

        // Check system DND if user wants to respect it
        if settings.respect_do_not_disturb {
            self.system_handler.is_dnd_active().await
        } else {
            Some(false)
        }
    }

    /// Get system DND status
    pub async fn get_system_dnd_status(&self) -> Option<bool> {
        self.system_handler.get_system_dnd_status().await
    }

    /// Enable or disable manual DND mode
    pub async fn set_manual_dnd(&self, enabled: bool) -> Result<()> {
        self.consent_manager.set_dnd_mode(enabled).await?;

        // Update in-memory settings
        let mut settings = self.settings.write().await;
        settings.manual_dnd_mode = enabled;

        log_info!("Manual DND mode set to: {}", enabled);
        Ok(())
    }

    /// Request notification permission from the system
    pub async fn request_permission(&self) -> Result<bool> {
        let granted = self.system_handler.request_permission().await?;
        self.consent_manager.set_system_permission(granted).await?;

        // Update in-memory settings
        let mut settings = self.settings.write().await;
        settings.system_permission_granted = granted;

        Ok(granted)
    }

    /// Set user consent for notifications
    pub async fn set_consent(&self, consent: bool) -> Result<()> {
        self.consent_manager.set_consent(consent).await?;

        // Update in-memory settings
        let mut settings = self.settings.write().await;
        settings.consent_given = consent;

        log_info!("User consent set to: {}", consent);
        Ok(())
    }

    /// Check if we should show a specific notification based on settings
    async fn should_show_notification(&self, notification: &Notification) -> bool {
        let settings = self.settings.read().await.clone();

        // Check basic consent and permissions
        if !settings.consent_given || !settings.system_permission_granted {
            return false;
        }

        if !recording_group_enabled(&settings, &notification.notification_type) { return false; }

        // Check DND status
        if self.is_dnd_active().await == Some(true) {
            // Only show critical notifications when DND is active
            match notification.priority {
                crate::notifications::types::NotificationPriority::Critical => {},
                _ => return false,
            }
        }

        // Check notification type specific settings
        match &notification.notification_type {
            NotificationType::RecordingStarted => settings.notification_preferences.show_recording_started,
            NotificationType::RecordingStopped => settings.notification_preferences.show_recording_stopped,
            NotificationType::RecordingPaused => settings.notification_preferences.show_recording_paused,
            NotificationType::RecordingResumed => settings.notification_preferences.show_recording_resumed,
            NotificationType::TranscriptionComplete => settings.notification_preferences.show_transcription_complete,
            NotificationType::MeetingReminder(_) => settings.notification_preferences.show_meeting_reminders,
            NotificationType::SystemError(_) => settings.notification_preferences.show_system_errors,
            NotificationType::Test => true, // Always show test notifications
        }
    }

    /// Clear all notifications
    pub async fn clear_notifications(&self) -> Result<()> {
        self.system_handler.clear_notifications().await
    }

    /// Check if the notification system is properly initialized and ready
    pub async fn is_ready(&self) -> bool {
        *self.initialized.read().await
    }

    /// Get notification statistics (for analytics/debugging)
    pub async fn get_stats(&self) -> NotificationStats {
        let settings = self.settings.read().await.clone();

        NotificationStats {
            consent_given: settings.consent_given,
            system_permission_granted: settings.system_permission_granted,
            manual_dnd_active: settings.manual_dnd_mode,
            system_dnd_active: self.get_system_dnd_status().await,
            recording_notifications_enabled: settings.notification_preferences.show_recording_started,
            meeting_reminders_enabled: settings.notification_preferences.show_meeting_reminders,
        }
    }
}

/// Notification system statistics
#[derive(Debug, Clone, serde::Serialize)]
pub struct NotificationStats {
    pub consent_given: bool,
    pub system_permission_granted: bool,
    pub manual_dnd_active: bool,
    pub system_dnd_active: Option<bool>,
    pub recording_notifications_enabled: bool,
    pub meeting_reminders_enabled: bool,
}
async fn submit_with_transport(
    allowed: bool,
    transport: impl std::future::Future<Output = Result<()>>,
) -> NotificationSubmission {
    if !allowed { return NotificationSubmission::Skipped { reason: "notification_settings".into() }; }
    match transport.await {
        Ok(()) => NotificationSubmission::submitted(),
        Err(error) => NotificationSubmission::Failed { reason: error.to_string() },
    }
}
fn recording_group_enabled(settings: &NotificationSettings, kind: &NotificationType) -> bool {
    settings.recording_notifications || !matches!(kind,
        NotificationType::RecordingStarted | NotificationType::RecordingStopped |
        NotificationType::RecordingPaused | NotificationType::RecordingResumed)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn submission_is_truthful_and_skipped_transport_is_never_polled() {
        assert_eq!(submit_with_transport(false, async { panic!("skipped transport was called") }).await,
            NotificationSubmission::Skipped { reason: "notification_settings".into() });
        assert_eq!(submit_with_transport(true, async { Ok(()) }).await,
            NotificationSubmission::Submitted { visibility: "unknown".into() });
        assert_eq!(submit_with_transport(true, async { Err(anyhow::anyhow!("synthetic submission failure")) }).await,
            NotificationSubmission::Failed { reason: "synthetic submission failure".into() });
    }
    #[test]
    fn overall_recording_flag_applies_to_all_recording_templates() {
        let mut settings = NotificationSettings::default(); settings.recording_notifications = false;
        for kind in [NotificationType::RecordingStarted, NotificationType::RecordingStopped, NotificationType::RecordingPaused, NotificationType::RecordingResumed] {
            assert!(!recording_group_enabled(&settings, &kind));
        }
        assert!(recording_group_enabled(&settings, &NotificationType::SystemError("synthetic".into())));
        assert!(recording_group_enabled(&settings, &NotificationType::Test));
    }
}
