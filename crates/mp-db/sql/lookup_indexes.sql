-- 按目标路径查整理历史（媒体服务器事件、手动登记、网页删除文件都会用到）原来要扫全表。
--
-- 每次启动都执行，已有就跳过；不登记为迁移，免得换回旧镜像时，旧版因为不认识这条记录而拒绝启动。
-- 只加索引：官方版的表、列和数据都不动，退回官方版后索引照常维护。路径可能超过 B 树单条上限（约 2700 字节），所以用
-- 只支持等值的哈希索引。

CREATE INDEX IF NOT EXISTS ix_mprs_transferhistory_dest ON public.transferhistory USING hash (dest);

-- 站内消息、签到与订阅通知发送前按来源查重，同样要扫全表。
CREATE INDEX IF NOT EXISTS ix_mprs_message_source ON public.message USING hash (source) WHERE source IS NOT NULL;
