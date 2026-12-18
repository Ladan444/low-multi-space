//! Onboarding wizard state machine (stage 6.2).
//!
//! No egui and no I/O here: the wizard only validates the draft and produces a
//! new [`AppConfig`]. The window lives in `onboarding_ui`, persistence in
//! `app::commit_config`.

use std::fmt;

use lms_canvas::ThemeId;
use lms_types::config::AppConfig;
use uuid::Uuid;

/// One wizard page. Later stages append Providers, Storage and Tutorial.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Profile,
}

impl Step {
    pub const ALL: [Step; 1] = [Step::Profile];

    pub fn index(self) -> usize {
        match self {
            Self::Profile => 0,
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Profile => "Профиль и тема",
        }
    }

    pub fn next(self) -> Option<Step> {
        Self::ALL.get(self.index() + 1).copied()
    }

    pub fn previous(self) -> Option<Step> {
        self.index()
            .checked_sub(1)
            .and_then(|index| Self::ALL.get(index).copied())
    }

    pub fn is_last(self) -> bool {
        self.index() + 1 == Self::ALL.len()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepError {
    NameRequired,
    NameTooLong { len: usize },
    NameHasControlChars,
    BioTooLong { len: usize },
    NoNextStep,
}

impl fmt::Display for StepError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NameRequired => f.write_str("Введите имя узла"),
            Self::NameTooLong { len } => {
                write!(f, "Имя длиннее 64 символов (сейчас {len})")
            }
            Self::NameHasControlChars => f.write_str("В имени не должно быть управляющих символов"),
            Self::BioTooLong { len } => {
                write!(f, "Текст «О себе» длиннее 2000 символов (сейчас {len})")
            }
            Self::NoNextStep => f.write_str("Это последний шаг"),
        }
    }
}

pub struct Wizard {
    base: AppConfig,
    draft: AppConfig,
    step: Step,
    theme: ThemeId,
    theme_before: ThemeId,
    name: String,
    bio: String,
    error: Option<StepError>,
}

impl Wizard {
    pub fn new(config: AppConfig, theme: ThemeId, default_name: Option<String>) -> Self {
        let name = config
            .profile
            .node_name
            .clone()
            .or(default_name)
            .unwrap_or_default();
        let bio = config.profile.user_bio.clone().unwrap_or_default();
        Self {
            base: config.clone(),
            draft: config,
            step: Step::Profile,
            theme,
            theme_before: theme,
            name,
            bio,
            error: None,
        }
    }

    pub fn step(&self) -> Step {
        self.step
    }

    /// Theme currently previewed by the wizard.
    pub fn theme(&self) -> ThemeId {
        self.theme
    }

    /// Theme the app had when the wizard opened.
    #[allow(dead_code)] // public wizard accessor, exercised by tests and later steps
    pub fn theme_before(&self) -> ThemeId {
        self.theme_before
    }

    /// Preview only: nothing is written to the config or to disk.
    pub fn preview_theme(&mut self, theme: ThemeId) {
        self.theme = theme;
    }

    #[allow(dead_code)] // public draft accessor, used by tests and later steps
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn name_mut(&mut self) -> &mut String {
        &mut self.name
    }

    #[allow(dead_code)] // public draft accessor, used by tests and later steps
    pub fn bio(&self) -> &str {
        &self.bio
    }

    pub fn bio_mut(&mut self) -> &mut String {
        &mut self.bio
    }

    pub fn error(&self) -> Option<&StepError> {
        self.error.as_ref()
    }

    pub fn next(&mut self) -> Result<(), StepError> {
        if let Err(error) = self.validate(self.step) {
            self.error = Some(error.clone());
            return Err(error);
        }
        match self.step.next() {
            Some(step) => {
                self.step = step;
                self.error = None;
                Ok(())
            }
            None => {
                let error = StepError::NoNextStep;
                self.error = Some(error.clone());
                Err(error)
            }
        }
    }

    pub fn back(&mut self) {
        if let Some(step) = self.step.previous() {
            self.step = step;
        }
    }

    /// Skip the wizard: keep the loaded config, restore the opening theme and
    /// assign a stable node id. The draft is discarded.
    pub fn skip(&mut self) -> AppConfig {
        self.theme = self.theme_before;
        let mut config = self.base.clone();
        config.onboarding_completed = true;
        if config.profile.node_id.is_none() {
            config.profile.node_id = Some(Uuid::new_v4());
        }
        config
    }

    pub fn finish(&mut self) -> Result<AppConfig, StepError> {
        for step in Step::ALL {
            if let Err(error) = self.validate(step) {
                self.error = Some(error.clone());
                return Err(error);
            }
        }

        let name = self.name.trim().to_owned();
        let bio = self.bio.trim();
        let mut config = self.draft.clone();
        config.onboarding_completed = true;
        config.profile.node_name = Some(name);
        config.profile.user_bio = if bio.is_empty() {
            None
        } else {
            Some(bio.to_owned())
        };
        config.ui.theme = Some(self.theme.id().to_owned());
        if config.profile.node_id.is_none() {
            config.profile.node_id = Some(Uuid::new_v4());
        }
        self.error = None;
        Ok(config)
    }

    fn validate(&self, _step: Step) -> Result<(), StepError> {
        let name = self.name.trim();
        if name.is_empty() {
            return Err(StepError::NameRequired);
        }
        if name.chars().any(char::is_control) {
            return Err(StepError::NameHasControlChars);
        }
        let name_len = name.chars().count();
        if name_len > 64 {
            return Err(StepError::NameTooLong { len: name_len });
        }
        let bio_len = self.bio.trim().chars().count();
        if bio_len > 2_000 {
            return Err(StepError::BioTooLong { len: bio_len });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lms_types::config::CONFIG_VERSION;

    fn sample_config() -> AppConfig {
        AppConfig::default()
    }

    #[test]
    fn new_wizard_starts_on_the_profile_step() {
        let mut config = sample_config();
        config.profile.node_name = Some("DESKTOP-7".to_owned());
        let wizard = Wizard::new(config, ThemeId::Willow, Some("fallback".to_owned()));
        assert_eq!(wizard.step(), Step::Profile);
        assert_eq!(wizard.theme(), ThemeId::Willow);
        assert_eq!(wizard.theme_before(), ThemeId::Willow);
        assert_eq!(wizard.name(), "DESKTOP-7");
        assert!(wizard.bio().is_empty());
        assert!(wizard.error().is_none());

        // The fallback fills a missing name.
        let wizard = Wizard::new(sample_config(), ThemeId::Bronze, Some("PC".to_owned()));
        assert_eq!(wizard.name(), "PC");
    }

    #[test]
    fn next_on_the_only_step_is_rejected() {
        let mut wizard = Wizard::new(sample_config(), ThemeId::Bronze, Some("PC".to_owned()));
        assert_eq!(wizard.next(), Err(StepError::NoNextStep));
        assert_eq!(wizard.step(), Step::Profile);
        assert_eq!(wizard.error(), Some(&StepError::NoNextStep));
    }

    #[test]
    fn back_on_the_first_step_keeps_it() {
        let mut wizard = Wizard::new(sample_config(), ThemeId::Bronze, Some("PC".to_owned()));
        wizard.back();
        assert_eq!(wizard.step(), Step::Profile);
    }

    #[test]
    fn finish_rejects_an_invalid_name() {
        let mut wizard = Wizard::new(sample_config(), ThemeId::Bronze, None);
        assert_eq!(wizard.finish(), Err(StepError::NameRequired));
        assert_eq!(wizard.error(), Some(&StepError::NameRequired));
    }

    #[test]
    fn finish_saves_the_profile_and_the_previewed_theme() {
        let mut base = sample_config();
        base.sync.udp_port = 45000;
        base.sync.tcp_port = 45001;
        let mut wizard = Wizard::new(base.clone(), ThemeId::Bronze, None);
        wizard.preview_theme(ThemeId::Linen);
        wizard.name_mut().push_str("  night-desk  ");
        wizard.bio_mut().push_str("  local-first  ");
        let finished = wizard.finish().expect("finish");
        assert!(finished.onboarding_completed);
        assert_eq!(finished.profile.node_name.as_deref(), Some("night-desk"));
        assert_eq!(finished.profile.user_bio.as_deref(), Some("local-first"));
        assert_eq!(finished.ui.theme.as_deref(), Some("linen"));
        assert!(finished.profile.node_id.is_some());
        assert_eq!(finished.version, base.version);
        assert_eq!(finished.sync, base.sync);
    }

    #[test]
    fn finish_keeps_an_existing_node_id() {
        let mut base = sample_config();
        base.profile.node_id = Some(Uuid::nil());
        let mut wizard = Wizard::new(base, ThemeId::Bronze, Some("PC".to_owned()));
        let finished = wizard.finish().expect("finish");
        assert_eq!(finished.profile.node_id, Some(Uuid::nil()));
    }

    #[test]
    fn skip_restores_the_theme_and_drops_the_draft() {
        let mut base = sample_config();
        base.ui.theme = Some("bronze".to_owned());
        let mut wizard = Wizard::new(base.clone(), ThemeId::Bronze, None);
        wizard.preview_theme(ThemeId::Linen);
        wizard.name_mut().push_str("draft name");
        wizard.bio_mut().push_str("draft bio");
        let skipped = wizard.skip();
        assert_eq!(wizard.theme(), ThemeId::Bronze);
        assert_eq!(wizard.theme_before(), ThemeId::Bronze);
        assert!(skipped.onboarding_completed);
        assert!(skipped.profile.node_id.is_some());
        assert!(skipped.profile.node_name.is_none());
        assert!(skipped.profile.user_bio.is_none());
        assert_eq!(skipped.ui.theme.as_deref(), Some("bronze"));
        assert_eq!(skipped.version, CONFIG_VERSION);
    }

    #[test]
    fn name_is_trimmed_and_limited() {
        let long = "x".repeat(64);
        let mut wizard = Wizard::new(sample_config(), ThemeId::Bronze, Some(long.clone()));
        assert!(wizard.finish().is_ok());

        let too_long = "x".repeat(65);
        let mut wizard = Wizard::new(sample_config(), ThemeId::Bronze, Some(too_long));
        assert_eq!(wizard.finish(), Err(StepError::NameTooLong { len: 65 }));

        let mut wizard = Wizard::new(sample_config(), ThemeId::Bronze, None);
        wizard.name_mut().push_str("bad\nname");
        assert_eq!(wizard.finish(), Err(StepError::NameHasControlChars));

        let mut wizard = Wizard::new(sample_config(), ThemeId::Bronze, None);
        wizard.name_mut().push_str("   ");
        assert_eq!(wizard.finish(), Err(StepError::NameRequired));
    }

    #[test]
    fn bio_is_optional_and_limited() {
        let mut wizard = Wizard::new(sample_config(), ThemeId::Bronze, Some("PC".to_owned()));
        let finished = wizard.finish().expect("empty bio");
        assert!(finished.profile.user_bio.is_none());

        let mut wizard = Wizard::new(sample_config(), ThemeId::Bronze, Some("PC".to_owned()));
        wizard.bio_mut().push_str(&"я".repeat(2000));
        assert!(wizard.finish().is_ok());

        let mut wizard = Wizard::new(sample_config(), ThemeId::Bronze, Some("PC".to_owned()));
        wizard.bio_mut().push_str(&"я".repeat(2001));
        assert_eq!(wizard.finish(), Err(StepError::BioTooLong { len: 2001 }));
    }
}
