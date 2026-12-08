//! The signup form and its field rules. Every broken rule is reported, one
//! [`FieldError`] per field, so the screen can mark each field at once.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::password::{MAX_PASSWORD_CHARS, MIN_PASSWORD_CHARS};
use crate::routes::{MAX_USERNAME_CHARS, is_invisible};

const MAX_TEXT_CHARS: usize = 100;

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SignupRequest {
    pub username: String,
    pub password: String,
    /// The person's name, so the admin knows who is asking.
    pub name: String,
    /// Company or team. May be empty.
    #[serde(default)]
    pub organization: String,
    /// A phone number or email the admin can reach them at.
    pub contact: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SignupField {
    Username,
    Password,
    Name,
    Organization,
    Contact,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum FieldErrorCode {
    Required,
    TooShort,
    TooLong,
    /// Control or invisible formatting characters.
    InvalidCharacters,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct FieldError {
    pub field: SignupField,
    pub code: FieldErrorCode,
}

/// The `params` of a 422 `invalid_signup` envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SignupFieldErrors {
    pub errors: Vec<FieldError>,
}

/// A form that passed every rule, text fields trimmed.
pub(crate) struct ValidSignup {
    pub(crate) username: String,
    pub(crate) password: String,
    pub(crate) name: String,
    pub(crate) organization: String,
    pub(crate) contact: String,
}

impl SignupRequest {
    pub(crate) fn validate(self) -> Result<ValidSignup, Vec<FieldError>> {
        let mut errors = Vec::new();
        let mut check = |field, problem: Option<FieldErrorCode>| {
            if let Some(code) = problem {
                errors.push(FieldError { field, code });
            }
        };
        check(
            SignupField::Username,
            text_problem(&self.username, true, MAX_USERNAME_CHARS),
        );
        let length = self.password.chars().count();
        check(
            SignupField::Password,
            if length < MIN_PASSWORD_CHARS {
                Some(FieldErrorCode::TooShort)
            } else if length > MAX_PASSWORD_CHARS {
                Some(FieldErrorCode::TooLong)
            } else {
                None
            },
        );
        check(
            SignupField::Name,
            text_problem(&self.name, true, MAX_TEXT_CHARS),
        );
        check(
            SignupField::Organization,
            text_problem(&self.organization, false, MAX_TEXT_CHARS),
        );
        check(
            SignupField::Contact,
            text_problem(&self.contact, true, MAX_TEXT_CHARS),
        );
        if !errors.is_empty() {
            return Err(errors);
        }
        Ok(ValidSignup {
            username: self.username.trim().to_owned(),
            password: self.password,
            name: self.name.trim().to_owned(),
            organization: self.organization.trim().to_owned(),
            contact: self.contact.trim().to_owned(),
        })
    }
}

fn text_problem(raw: &str, required: bool, max_chars: usize) -> Option<FieldErrorCode> {
    let text = raw.trim();
    if text.is_empty() {
        return required.then_some(FieldErrorCode::Required);
    }
    if text.chars().count() > max_chars {
        return Some(FieldErrorCode::TooLong);
    }
    if text.chars().any(|c| c.is_control() || is_invisible(c)) {
        return Some(FieldErrorCode::InvalidCharacters);
    }
    None
}
