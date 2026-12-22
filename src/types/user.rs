use serde::{
   Deserialize,
   Serialize,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VerifiedType {
   #[default]
   None,
   Blue,
   Business,
   Government,
}

/// What a [`User`]'s number of posts, likes or media is when X's answer did not
/// say. The Android app's search asks for fewer of an author's numbers than the
/// web client's, and 0 would be a wrong answer.
pub const UNKNOWN_COUNT: i64 = -1;

#[expect(
   clippy::struct_field_names,
   reason = "user_pic matches the API field name"
)]
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct User {
   pub id:                String,
   pub username:          String,
   pub fullname:          String,
   pub location:          String,
   pub account_based_in:  String,
   pub connection_source: String,
   pub location_accurate: Option<bool>,
   pub website:           String,
   pub bio:               String,
   pub user_pic:          String,
   pub banner:            String,
   pub pinned_tweet:      i64,
   pub following:         i64,
   pub followers:         i64,
   pub tweets:            i64,
   pub likes:             i64,
   pub media:             i64,
   pub verified_type:     VerifiedType,
   pub protected:         bool,
   pub suspended:         bool,
   /// X reported at least one highlight. False also covers missing metadata.
   pub has_highlights:    bool,
   #[serde(with = "time::serde::timestamp::option")]
   pub join_date:         Option<time::OffsetDateTime>,
}

/// X's "About this account" record.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AccountContext {
   pub account_based_in:  String,
   pub connection_source: String,
   pub location_accurate: Option<bool>,
}

impl AccountContext {
   /// Whether X returned anything worth showing.
   pub const fn is_empty(&self) -> bool {
      self.account_based_in.is_empty() && self.connection_source.is_empty()
   }
}

impl User {
   pub const fn is_empty(&self) -> bool {
      self.id.is_empty()
   }
}
