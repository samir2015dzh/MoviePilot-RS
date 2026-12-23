-- 设置里的本地下载目录与媒体库目录，每行一个
SELECT DISTINCT path FROM systemconfig, json_array_elements(value::json) AS item,
    LATERAL (VALUES (item->>'download_path', item->>'storage'), (item->>'library_path', item->>'library_storage')) AS found(path, storage)
WHERE key = 'Directories' AND coalesce(storage, 'local') = 'local' AND path LIKE '/%';
