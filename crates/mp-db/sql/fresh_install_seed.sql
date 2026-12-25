-- 全新安装时在 0001_baseline 之后写入的初始数据。
--
-- 官方版全新安装是「空库 create_all 后从头执行整条 Alembic 链」，链上的数据迁移会写入 systemconfig；结构基线只含结构，
-- 所以 Rust 版全新安装时在同一事务里补上 Rust 版用得到的 4 行。不带 id 按顺序插入，IDENTITY 分配 1–4。
-- 只在全新安装时执行；接管已有库时不执行（库里已有这些数据，或已被用户改过）。
--
-- 来源：官方镜像 v3.3.9（Alembic head f3a7c1d9e2b4）在空库上启动后的 systemconfig。与官方的差别：
--   Storages 只留本地存储（官方另带四种网盘的空项，Rust 版不支持）；
--   不写 ChannelSettings（Rust 版的渠道在 Notifications 里，见 mp-message 的 channel_settings）。
-- 基线 revision 变化时需要重新核对。

INSERT INTO public.systemconfig (key, value) VALUES ('Storages', E'[{"type": "local", "name": "\\u672c\\u5730", "config": {}}]');
INSERT INTO public.systemconfig (key, value) VALUES ('NotificationSwitchs', E'[{"type": "\\u8d44\\u6e90\\u4e0b\\u8f7d", "action": "all"}, {"type": "\\u6574\\u7406\\u5165\\u5e93", "action": "all"}, {"type": "\\u8ba2\\u9605", "action": "all"}, {"type": "\\u7ad9\\u70b9", "action": "admin"}, {"type": "\\u5a92\\u4f53\\u670d\\u52a1\\u5668", "action": "admin"}, {"type": "\\u624b\\u52a8\\u5904\\u7406", "action": "admin"}, {"type": "\\u63d2\\u4ef6", "action": "admin"}, {"type": "\\u5176\\u5b83", "action": "admin"}]');
INSERT INTO public.systemconfig (key, value) VALUES ('TorrentsPriority', '["torrent", "upload", "seeder"]');
INSERT INTO public.systemconfig (key, value) VALUES ('NotificationTemplates', '{"organizeSuccess": {}, "downloadAdded": {}, "subscribeAdded": {}, "subscribeComplete": {}}');
