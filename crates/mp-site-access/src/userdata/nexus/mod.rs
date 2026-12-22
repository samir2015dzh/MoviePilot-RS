//! `NexusPHP` 及其变体的解析器。

mod audiences;
mod hhanclub;
mod php;
mod project;
mod rabbit;
mod starspace;

pub(super) use audiences::NexusAudiences;
pub(super) use hhanclub::NexusHhanclub;
pub(super) use php::NexusPhp;
pub(super) use project::NexusProject;
pub(super) use rabbit::NexusRabbit;
pub(super) use starspace::StarSpace;

use mp_lxml::Node;
use mp_torrent::transport::BoxFuture;

use super::SiteParser;
use super::session::{Session, Step, UnreadMessage};

/// `NexusPHP` 变体：默认使用通用规则（[`php`]），变体只改写不同的步骤。
trait Nexus: Send {
    fn configure(&mut self, _s: &mut Session<'_>) {}

    fn site_page(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        php::site_page(s, html);
        Ok(())
    }

    fn base_info(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        php::base_info(self, s, html)
    }

    fn traffic_info(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        php::traffic_info(s, html)
    }

    fn detail_info(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        php::detail_info(self, s, html)
    }

    /// 首页显示的未读消息数。
    fn message_unread(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        php::message_unread(s, html)
    }

    /// 详情页显示的用户等级。
    fn user_level(&mut self, s: &mut Session<'_>, root: Node<'_>) -> Step {
        php::user_level(s, root)
    }

    fn seeding_info(
        &mut self,
        s: &mut Session<'_>,
        html: &str,
        multi_page: bool,
    ) -> Step<Option<String>> {
        php::seeding_info(s, html, multi_page)
    }

    fn unread_links(
        &mut self,
        _s: &mut Session<'_>,
        html: &str,
        links: &mut Vec<String>,
    ) -> Step<Option<String>> {
        php::unread_links(html, links)
    }

    fn message_content(&mut self, _s: &mut Session<'_>, html: &str) -> Step<UnreadMessage> {
        php::message_content(html)
    }

    fn unread_messages<'a>(&'a mut self, s: &'a mut Session<'_>) -> BoxFuture<'a, Step>
    where
        Self: Sized,
    {
        Box::pin(super::read_messages(self, s))
    }

    fn seeding_pages<'a>(&'a mut self, s: &'a mut Session<'_>) -> BoxFuture<'a, Step>
    where
        Self: Sized,
    {
        Box::pin(php::seeding_pages(self, s))
    }
}

impl<T: Nexus> SiteParser for T {
    fn configure(&mut self, s: &mut Session<'_>) {
        Nexus::configure(self, s);
    }

    fn site_page(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        Nexus::site_page(self, s, html)
    }

    fn base_info(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        Nexus::base_info(self, s, html)
    }

    fn detail_info(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        Nexus::detail_info(self, s, html)
    }

    fn traffic_info(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        Nexus::traffic_info(self, s, html)
    }

    fn seeding_info(
        &mut self,
        s: &mut Session<'_>,
        html: &str,
        multi_page: bool,
    ) -> Step<Option<String>> {
        Nexus::seeding_info(self, s, html, multi_page)
    }

    fn unread_links(
        &mut self,
        s: &mut Session<'_>,
        html: &str,
        links: &mut Vec<String>,
    ) -> Step<Option<String>> {
        Nexus::unread_links(self, s, html, links)
    }

    fn message_content(&mut self, s: &mut Session<'_>, html: &str) -> Step<UnreadMessage> {
        Nexus::message_content(self, s, html)
    }

    fn unread_messages<'a>(&'a mut self, s: &'a mut Session<'_>) -> BoxFuture<'a, Step> {
        Nexus::unread_messages(self, s)
    }

    fn seeding_pages<'a>(&'a mut self, s: &'a mut Session<'_>) -> BoxFuture<'a, Step> {
        Nexus::seeding_pages(self, s)
    }
}
