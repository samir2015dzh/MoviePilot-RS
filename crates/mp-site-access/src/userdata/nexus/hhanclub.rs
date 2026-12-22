//! 憨憨（Python `nexus_hhanclub.py`）。

use mp_lxml::Node;

use super::super::session::{ParseError, Session, Step, page, required};
use super::super::text::{capture, first_text, parse_float, parse_size, prepare, re, share_ratio};
use super::{Nexus, php};

/// 憨憨。
#[derive(Debug, Default)]
pub(crate) struct NexusHhanclub;

impl Nexus for NexusHhanclub {
    fn traffic_info(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        php::traffic_info(s, html)?;
        let document = required(&prepare(html))?;
        let root = document.root();
        let panel = |path: &str| -> Step<String> {
            root.select(&format!(
                r#"//*[@id="user-info-panel"]/div[2]/{path}/text()"#
            ))?
            .first()
            .map(|n| n.string())
            .ok_or_else(ParseError::structure)
        };
        let size = re!(r#"[_<>/a-zA-Z\-="'\s#;]+([\d,.\s]+[KMGTPI]*B)"#);
        let upload = panel("div[2]/div[4]")?;
        let download = panel("div[2]/div[5]")?;
        let ratio = panel("div[1]/div[1]/div")?;
        s.user.upload = capture(size, &upload).map_or(0, |v| parse_size(&v));
        s.user.download = capture(size, &download).map_or(0, |v| parse_size(&v));
        s.user.ratio = Some(
            capture(
                re!(r#"分享率\][:：_<>/a-zA-Z\-="'\s#;]+([\d,.\s]+)"#),
                &ratio,
            )
            .map_or_else(
                || share_ratio(s.user.upload, s.user.download),
                |v| parse_float(&v),
            ),
        );
        Ok(())
    }

    fn detail_info(&mut self, s: &mut Session<'_>, html: &str) -> Step {
        php::detail_info(self, s, html)?;
        let Some(document) = page(html)? else {
            return Ok(());
        };
        if let Some(date) = first_text(
            document.root(),
            r#"//span[contains(text(), "加入日期")]/following-sibling::span/span/@title"#,
        )? {
            s.user.join_at = s.datetime(&date);
        }
        Ok(())
    }

    fn user_level(&mut self, s: &mut Session<'_>, root: Node<'_>) -> Step {
        php::user_level(s, root)?;
        if let Some(level) = root
            .select(r#"//b[contains(@class, "_Name")]/text()"#)?
            .first()
        {
            s.user.user_level = level.string().into();
        }
        Ok(())
    }
}
