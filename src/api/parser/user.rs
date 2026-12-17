use crate::{
   api::schema::{
      UserData,
      UserLegacy,
      UserResultData,
   },
   error::{
      Error,
      Result,
   },
   types::{
      User,
      VerifiedType,
   },
   utils::formatters::parse_twitter_time,
};

/// Parse a user from typed GraphQL response.
pub fn parse_user(data: &UserResultData) -> Result<User> {
   let user_data = data
      .user
      .as_ref()
      .or(data.user_result.as_ref())
      .or(data.user_results.as_ref())
      .and_then(|nested| nested.result.as_deref())
      .ok_or_else(|| Error::UserNotFound("User data not found in response".into()))?;

   parse_user_object(user_data)
}

/// Parse a user object (from `NestedResult` or direct).
pub fn parse_user_object(raw: &UserData) -> Result<User> {
   User::try_from(raw)
}

impl TryFrom<&UserData> for User {
   type Error = Error;

   fn try_from(raw: &UserData) -> Result<Self> {
      // Handle UserUnavailable
      if raw.__typename.as_deref() == Some("UserUnavailable") {
         let reason = raw.reason.as_deref().unwrap_or("unavailable");
         return if reason == "Suspended" {
            Err(Error::UserSuspended(reason.to_owned()))
         } else {
            Err(Error::UserNotFound(reason.to_owned()))
         };
      }

      let default_legacy = UserLegacy::default();
      let legacy = raw.legacy.as_ref().unwrap_or(&default_legacy);

      let id = raw
         .rest_id
         .as_deref()
         .or(legacy.id_str.as_deref())
         .unwrap_or_default()
         .to_owned();

      if id.is_empty() {
         return Err(Error::UserNotFound("No user ID found".into()));
      }

      let username = legacy.screen_name.clone().unwrap_or_default();
      let fullname = legacy.name.clone().unwrap_or_default();
      let bio = legacy.description.clone().unwrap_or_default();
      let location = legacy.location.clone().unwrap_or_default();

      let website = legacy
         .entities
         .first()
         .or_else(|| raw.profile_bio.as_ref()?.entities.first())
         .and_then(|url_item| url_item.expanded_url.as_deref())
         .or_else(|| {
            raw.website
               .as_ref()?
               .url
               .as_deref()
               .filter(|url| !url.is_empty())
         })
         .unwrap_or_default()
         .to_owned();

      let user_pic = legacy
         .profile_image_url_https
         .as_deref()
         .unwrap_or_default()
         .replace("_normal", "_400x400");

      let banner = {
         let url = legacy
            .profile_banner_url
            .as_deref()
            .or_else(|| raw.banner.as_ref()?.image_url.as_deref())
            .unwrap_or_default();
         if url.is_empty() {
            let color = legacy.profile_link_color.as_deref().unwrap_or_default();
            if color.is_empty() {
               String::new()
            } else {
               format!("#{color}")
            }
         } else {
            format!("{url}/1500x500")
         }
      };

      let relationship = raw.relationship_counts.as_ref();
      let tweet_counts = raw.tweet_counts.as_ref();
      let followers = relationship
         .and_then(|counts| counts.followers)
         .unwrap_or(legacy.followers_count);
      let following = relationship
         .and_then(|counts| counts.following)
         .unwrap_or(legacy.friends_count);
      let tweets = tweet_counts
         .and_then(|counts| counts.tweets)
         .unwrap_or(legacy.statuses_count);
      let media = tweet_counts
         .and_then(|counts| counts.media_tweets)
         .unwrap_or(legacy.media_count);
      let likes = raw
         .action_counts
         .as_ref()
         .and_then(|counts| counts.favorites_count)
         .unwrap_or(legacy.favourites_count);
      let protected = raw
         .privacy
         .as_ref()
         .map(|pr| pr.protected)
         .or(legacy.protected)
         .unwrap_or(false);
      let suspended = raw.unavailable_message;
      let has_highlights = raw
         .highlights_info
         .as_ref()
         .and_then(|info| info.highlighted_tweets)
         .is_some_and(|count| count > 0);

      let is_blue = raw.is_blue_verified.unwrap_or(false);
      // Check verified_type first -- Business/Government accounts also have
      // is_blue_verified=true
      let verified_type = match legacy.verified_type.as_deref() {
         Some("Business") => VerifiedType::Business,
         Some("Government") => VerifiedType::Government,
         _ if is_blue => VerifiedType::Blue,
         _ => VerifiedType::None,
      };

      let join_date = legacy
         .created_at
         .as_deref()
         .or_else(|| {
            let core = raw.core.as_ref()?;
            core.created_at.as_deref()
         })
         .and_then(parse_twitter_time);

      let pinned_tweet = legacy
         .pinned_tweet_ids_str
         .as_ref()
         .or_else(|| raw.pinned_items.as_ref()?.tweet_ids_str.as_ref())
         .and_then(|ids| ids.first())
         .and_then(|id_str| id_str.parse().ok())
         .unwrap_or(0);

      // Fallback to support newer GraphQL updates where fields moved out of legacy
      let (username, fullname, user_pic, bio, location, verified_type) =
         if username.is_empty() || user_pic.is_empty() {
            let fb_username = raw
               .core
               .as_ref()
               .and_then(|core| core.screen_name.as_deref())
               .unwrap_or_default()
               .to_owned();
            let fb_fullname = raw
               .core
               .as_ref()
               .and_then(|core| core.name.as_deref())
               .unwrap_or_default()
               .to_owned();
            let fb_user_pic = raw
               .avatar
               .as_ref()
               .and_then(|avatar| avatar.image_url.as_deref())
               .unwrap_or_default()
               .replace("_normal", "_400x400");
            let fb_location = raw
               .location
               .as_ref()
               .and_then(|loc| loc.location.as_deref())
               .unwrap_or_default()
               .to_owned();
            let fb_bio = raw
               .profile_bio
               .as_ref()
               .and_then(|bio_data| bio_data.description.as_deref())
               .unwrap_or_default()
               .to_owned();

            // Check verified_type first -- Business/Government override blue
            let fb_verified_type = match raw
               .verification
               .as_ref()
               .and_then(|ver| ver.verified_type.as_deref())
            {
               Some("Business") => VerifiedType::Business,
               Some("Government") => VerifiedType::Government,
               _ if is_blue => VerifiedType::Blue,
               _ => verified_type,
            };

            (
               if fb_username.is_empty() {
                  username
               } else {
                  fb_username
               },
               if fb_fullname.is_empty() {
                  fullname
               } else {
                  fb_fullname
               },
               if fb_user_pic.is_empty() {
                  user_pic
               } else {
                  fb_user_pic
               },
               if fb_bio.is_empty() { bio } else { fb_bio },
               if fb_location.is_empty() {
                  location
               } else {
                  fb_location
               },
               fb_verified_type,
            )
         } else {
            (username, fullname, user_pic, bio, location, verified_type)
         };

      Ok(Self {
         id,
         username,
         fullname,
         location,
         account_based_in: String::new(),
         connection_source: String::new(),
         location_accurate: None,
         website,
         bio,
         user_pic,
         banner,
         pinned_tweet,
         following,
         followers,
         tweets,
         likes,
         media,
         verified_type,
         protected,
         suspended,
         has_highlights,
         join_date,
      })
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn reads_the_web_client_user_shape_without_legacy() {
      let raw: UserData = serde_json::from_str(
         r#"{
            "__typename": "User",
            "rest_id": "11348282",
            "is_blue_verified": true,
            "core": {"created_at": "Wed Dec 19 20:20:32 +0000 2007", "name": "NASA", "screen_name": "NASA"},
            "avatar": {"image_url": "https://pbs.twimg.com/profile_images/1/a_normal.jpg"},
            "banner": {"image_url": "https://pbs.twimg.com/profile_banners/11348282/1788992290"},
            "relationship_counts": {"followers": 92333956, "following": 115},
            "tweet_counts": {"media_tweets": 28192, "tweets": 74412},
            "action_counts": {"favorites_count": 17027},
            "profile_bio": {"description": "Exploring the universe.", "entities": {"description": {}, "url": {"urls": [{"display_url": "nasa.gov", "expanded_url": "http://www.nasa.gov/", "indices": [0, 23], "url": "https://t.co/x"}]}}},
            "location": {"location": "Pale Blue Dot"},
            "privacy": {"protected": false},
            "verification": {"verified": false, "verified_type": "Government"},
            "pinned_items": {"tweet_ids_str": ["2107896916595884177"]}
         }"#,
      )
      .unwrap();
      let user = User::try_from(&raw).unwrap();
      assert_eq!(user.username, "NASA");
      assert_eq!(user.fullname, "NASA");
      assert_eq!(user.followers, 92_333_956);
      assert_eq!(user.following, 115);
      assert_eq!(user.tweets, 74_412);
      assert_eq!(user.media, 28_192);
      assert_eq!(user.likes, 17_027);
      assert_eq!(user.website, "http://www.nasa.gov/");
      assert_eq!(
         user.banner,
         "https://pbs.twimg.com/profile_banners/11348282/1788992290/1500x500"
      );
      assert_eq!(user.pinned_tweet, 2_107_896_916_595_884_177);
      assert_eq!(user.bio, "Exploring the universe.");
      assert_eq!(user.location, "Pale Blue Dot");
      assert_eq!(user.verified_type, VerifiedType::Government);
      assert!(user.join_date.is_some());
      assert!(!user.has_highlights);
   }

   #[test]
   fn highlights_are_independent_of_the_post_count_and_ability_to_add_more() {
      for count in [serde_json::json!("9"), serde_json::json!(9)] {
         let raw = serde_json::from_value::<UserData>(serde_json::json!({
            "__typename":"User", "rest_id":"42", "core":{"screen_name":"Apple"},
            "tweet_counts":{"tweets":0,"media_tweets":0},
            "highlights_info":{"highlighted_tweets":count}
         }))
         .unwrap();
         let user = User::try_from(&raw).unwrap();
         assert_eq!((user.tweets, user.media), (0, 0));
         assert!(user.has_highlights);
      }
   }

   #[test]
   fn highlights_require_a_count() {
      let raw: UserData = serde_json::from_str(
         r#"{
            "__typename": "User",
            "rest_id": "1",
            "core": {"name": "NFL", "screen_name": "NFL"},
            "highlights_info": {"can_highlight_tweets": true, "highlighted_tweets": "187"}
         }"#,
      )
      .unwrap();
      assert!(User::try_from(&raw).unwrap().has_highlights);

      let empty: UserData = serde_json::from_str(
         r#"{
            "__typename": "User",
            "rest_id": "2",
            "core": {"name": "Quiet", "screen_name": "quiet"},
            "highlights_info": {"can_highlight_tweets": true, "highlighted_tweets": "0"}
         }"#,
      )
      .unwrap();
      assert!(!User::try_from(&empty).unwrap().has_highlights);
   }

   #[test]
   fn sidebar_user_recommendations_v2_record_parses_all_counts_and_fields() {
      let payload = r#"{
         "sidebar_user_recommendations": [
            {
               "token": "CgAB3jjISeQ3ppwIAAIAAAACCAAEAAAAgwA=",
               "user_results": {
                  "result": {
                     "__typename": "User",
                     "action_counts": { "favorites_count": 33861 },
                     "avatar": { "image_url": "https://pbs.twimg.com/profile_images/1635597351711539201/dyh7qz1y_normal.jpg" },
                     "banner": { "image_url": "https://pbs.twimg.com/profile_banners/1169573577454055424/1678790284" },
                     "core": {
                        "created_at": "Thu Sep 05 11:30:57 +0000 2019",
                        "name": "DMK_Updates",
                        "screen_name": "DMK_Updates"
                     },
                     "is_blue_verified": true,
                     "location": { "location": "Chennai, India" },
                     "pinned_items": { "tweet_ids_str": ["1664630200754225154"] },
                     "privacy": { "protected": false },
                     "profile_bio": { "description": "Tweets Are Personal", "entities": { "description": {} } },
                     "relationship_counts": { "followers": 36871, "following": 2760 },
                     "rest_id": "1169573577454055424",
                     "tweet_counts": { "media_tweets": 7045, "tweets": 40440 },
                     "verification": { "verified": false },
                     "website": { "url": "https://example.org" }
                  }
               }
            }
         ]
      }"#;
      let data: crate::api::schema::SidebarUserRecommendationsData =
         serde_json::from_str(payload).unwrap();
      assert_eq!(data.sidebar_user_recommendations.len(), 1);
      let raw = data.sidebar_user_recommendations[0]
         .user_results
         .as_ref()
         .unwrap()
         .result
         .as_deref()
         .unwrap();
      let user = User::try_from(raw).unwrap();
      assert_eq!(user.id, "1169573577454055424");
      assert_eq!(user.username, "DMK_Updates");
      assert_eq!(user.fullname, "DMK_Updates");
      assert_eq!(user.followers, 36_871);
      assert_eq!(user.following, 2_760);
      assert_eq!(user.tweets, 40_440);
      assert_eq!(user.media, 7_045);
      assert_eq!(user.likes, 33_861);
      assert_eq!(user.pinned_tweet, 1_664_630_200_754_225_154);
      assert_eq!(user.location, "Chennai, India");
      assert_eq!(user.website, "https://example.org");
      assert_eq!(user.verified_type, VerifiedType::Blue);
      assert!(!user.protected);
   }
}
