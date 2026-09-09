//! Built-in downloaders — the Downloaders lane.

pub mod feed;
pub mod html;
pub mod jsonapi;
pub mod sitemap;

use rssa_core::plugin::DownloaderFactory;
use std::sync::Arc;

/// Every downloader shipped with rssa.
pub fn builtin() -> Vec<Arc<dyn DownloaderFactory>> {
    vec![
        Arc::new(feed::FeedFactory),
        Arc::new(html::HtmlFactory),
        Arc::new(jsonapi::JsonApiFactory),
        Arc::new(sitemap::SitemapFactory),
    ]
}
