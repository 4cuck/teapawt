//! The sections of `/timeline`: X's topic timelines, by name.

/// One topic timeline of X's Android app.
#[derive(Debug, PartialEq, Eq)]
pub struct Section {
   /// The path segment, and what the API calls `section`.
   pub slug:  &'static str,
   pub label: &'static str,
   /// The heading it is listed under.
   pub group: &'static str,
   /// What the app sends as `tag` with its `HomeTimeline` query.
   pub tag:   &'static str,
}

const fn section(
   group: &'static str,
   slug: &'static str,
   label: &'static str,
   tag: &'static str,
) -> Section {
   Section {
      slug,
      label,
      group,
      tag,
   }
}

const NEWS: &str = "News";
const SPORTS: &str = "Sports";
const TECH: &str = "Tech and money";
const CULTURE: &str = "Culture";
const LIFE: &str = "Life";

/// Every section, those of one group together.
///
/// Names and tags are X's own, from the phone's recordings of 2026-12-24: the
/// tabs it had pinned (`PinnedTimelinesQuery`), the topics offered at signup,
/// and the filters of For you. NFL, NBA, Baseball and College Football are
/// pinned under other tags, and asked for under the ones here.
pub const SECTIONS: &[Section] = &[
   section(NEWS, "news", "News", "1925949634972626944"),
   section(NEWS, "politics", "Politics", "1925952771733262336"),
   section(NEWS, "elections", "Elections", "1925952820714332161"),
   section(NEWS, "crime", "Crime", "1925952744239620096"),
   section(SPORTS, "sports", "Sports", "1925949452197478400"),
   section(SPORTS, "nfl", "NFL", "1000000000000000005"),
   section(SPORTS, "nba", "NBA", "1000000000000000007"),
   section(SPORTS, "college-football", "College Football", "1000000000000000009"),
   section(SPORTS, "baseball", "Baseball", "1000000000000000006"),
   section(SPORTS, "soccer", "Soccer", "1925950498420469760"),
   section(SPORTS, "formula-1", "Formula 1", "1925950746756800513"),
   section(TECH, "technology", "Technology", "1925949722688126976"),
   section(TECH, "ai", "Artificial Intelligence", "1925953013547450368"),
   section(TECH, "science", "Science", "1925949744683114496"),
   section(TECH, "biotech", "Biotech", "1925953107038519296"),
   section(TECH, "business", "Business & Finance", "1925949659857530880"),
   section(TECH, "markets", "Financial Markets", "1925952876284727296"),
   section(TECH, "crypto", "Crypto", "1925949693290295298"),
   section(CULTURE, "movies-tv", "Movies & TV", "1925949788068909057"),
   section(CULTURE, "music", "Music", "1925949604224196608"),
   section(CULTURE, "jazz", "Jazz", "1925952300213768192"),
   section(CULTURE, "gaming", "Gaming", "1925949766673797120"),
   section(CULTURE, "celebrity", "Celebrity", "1925949555071176704"),
   section(CULTURE, "memes", "Memes", "1925949876694556672"),
   section(CULTURE, "digital-art", "Digital Art", "1925954197326831616"),
   section(CULTURE, "fashion", "Fashion", "1925949932181082112"),
   section(LIFE, "food", "Food", "1925949835649126400"),
   section(LIFE, "travel", "Travel", "1925949812844769280"),
   section(LIFE, "health", "Health & Fitness", "1925949856834588672"),
   section(LIFE, "mental-health", "Mental Health", "1925953421338726400"),
   section(LIFE, "home-garden", "Home & Garden", "1925950341452845057"),
   section(LIFE, "pets", "Pets", "1925950249245282304"),
];

/// The section a path names, in whatever case it is written.
#[must_use]
pub fn section_named(slug: &str) -> Option<&'static Section> {
   SECTIONS
      .iter()
      .find(|section| section.slug.eq_ignore_ascii_case(slug.trim()))
}

/// [`SECTIONS`] in their groups, in order.
pub fn section_groups() -> impl Iterator<Item = &'static [Section]> {
   SECTIONS.chunk_by(|one, next| one.group == next.group)
}

#[cfg(test)]
mod tests {
   use std::collections::HashSet;

   use super::*;

   #[test]
   fn every_section_has_a_path_and_a_tag_of_its_own() {
      let mut slugs = HashSet::new();
      let mut tags = HashSet::new();
      for section in SECTIONS {
         assert!(slugs.insert(section.slug), "{}", section.slug);
         assert!(tags.insert(section.tag), "{}", section.tag);
         assert!(
            section
               .slug
               .bytes()
               .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
         );
         assert!(section.tag.len() == 19 && section.tag.bytes().all(|byte| byte.is_ascii_digit()));
      }
      assert_eq!(section_named("NFL").unwrap().label, "NFL");
      assert!(section_named("nope").is_none() && section_named("").is_none());
   }

   #[test]
   fn a_group_is_listed_once() {
      let groups: Vec<_> = section_groups().map(|group| group[0].group).collect();
      assert_eq!(groups, [NEWS, SPORTS, TECH, CULTURE, LIFE]);
      assert_eq!(section_groups().map(<[Section]>::len).sum::<usize>(), SECTIONS.len());
   }
}
