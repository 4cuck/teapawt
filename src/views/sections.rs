//! `/timeline`: the list of sections, and the posts of one.

use maud::{
   Markup,
   html,
};

use crate::{
   config::Config,
   types::{
      Prefs,
      SECTIONS,
      Section,
      Timeline,
      section_groups,
   },
   utils::formatters,
   views::tweet::TweetRenderer,
};

/// Where a section is shown.
#[must_use]
pub fn section_href(section: &Section) -> String {
   format!("/timeline/{}", section.slug)
}

/// Every section by group. It is a page of links and asks X for nothing.
pub fn render_index() -> Markup {
   html! {
       div class="timeline-container explore-page" {
           div class="timeline-header explore-head" {
               h1 { "Timelines" }
               p class="explore-intro" { "Pick a section to read the posts X puts in it." }
           }
           @for group in section_groups() {
               section class="section-group" {
                   h2 { (group[0].group) }
                   ul class="section-list" {
                       @for section in group {
                           li { a href=(section_href(section)) { (section.label) } }
                       }
                   }
               }
           }
       }
   }
}

/// One section, with links to the others of its group.
pub fn render_section(
   section: &Section,
   timeline: &Timeline,
   config: &Config,
   prefs: &Prefs,
   continuation: bool,
) -> Markup {
   html! {
       div class="timeline-container explore-page" {
           div class="timeline-header explore-head" {
               h1 { (section.label) }
               p class="explore-intro" { a href="/timeline" { "All sections" } }
           }
           nav class="explore-tabbar" aria-label=(format!("{} sections", section.group)) {
               ul class="tab explore-tabs" {
                   @for other in SECTIONS.iter().filter(|other| other.group == section.group) {
                       li class=(if other == section { "tab-item active" } else { "tab-item" }) {
                           a href=(section_href(other)) aria-current=(if other == section { "page" } else { "false" }) {
                               (other.label)
                           }
                       }
                   }
               }
           }
           (render_posts(section, timeline, config, prefs, continuation))
       }
   }
}

/// The posts alone, which is what infinite scroll asks for.
pub fn render_posts(
   section: &Section,
   timeline: &Timeline,
   config: &Config,
   prefs: &Prefs,
   continuation: bool,
) -> Markup {
   let empty = timeline.content.iter().all(Vec::is_empty);
   let more = timeline
      .bottom
      .as_deref()
      .filter(|_| !empty)
      .map(|cursor| formatters::cursor_url(&section_href(section), cursor));
   html! {
       div class="timeline explore-timeline" {
           @for tweet in timeline.content.iter().flatten() {
               (TweetRenderer::new(tweet, config, false).maybe_prefs(Some(prefs)).render())
           }
           @if let Some(url) = more {
               div class="show-more" {
                   a href=(url) rel="nofollow" { "Load more" }
               }
           } @else if empty && !continuation {
               div class="timeline-header" {
                   h2 class="timeline-none" { "Nothing here right now" }
                   p class="explore-intro" { "Try another section." }
               }
           } @else {
               div class="timeline-footer" {
                   h2 class="timeline-end" { "No more items" }
               }
           }
       }
   }
}

#[cfg(test)]
mod tests {
   use super::*;
   use crate::types::{
      Tweet,
      section_named,
   };

   #[test]
   fn the_index_links_every_section() {
      let page = render_index().into_string();
      for section in SECTIONS {
         assert!(page.contains(&format!("href=\"/timeline/{}\"", section.slug)));
      }
      assert!(page.contains("Business &amp; Finance"));
   }

   #[test]
   fn a_page_leads_to_the_next_only_while_it_has_posts() {
      let config = Config::for_tests();
      let prefs = Prefs::default();
      let nfl = section_named("nfl").unwrap();
      let page = |content: Vec<Vec<Tweet>>, continuation| {
         let timeline = Timeline {
            content,
            bottom: Some("DAAB+c=".to_owned()),
            ..Timeline::default()
         };
         render_section(nfl, &timeline, &config, &prefs, continuation).into_string()
      };
      let post = Tweet {
         id: 20,
         available: true,
         ..Tweet::default()
      };
      let full = page(vec![vec![post]], false);
      assert!(full.contains("/timeline/nfl?cursor=DAAB%2Bc%3D"), "{full}");
      assert!(full.contains("href=\"/timeline/nba\"") && !full.contains("href=\"/timeline/news\""));

      let none = page(Vec::new(), false);
      assert!(none.contains("Nothing here right now") && !none.contains("cursor="));
      let last = page(Vec::new(), true);
      assert!(last.contains("No more items") && !last.contains("cursor="));
   }
}
