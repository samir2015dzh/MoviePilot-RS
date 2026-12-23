-- 启用中的下载器与媒体服务器的地址，每行「类别<TAB>名称<TAB>地址」
\pset fieldsep '\t'
SELECT CASE key WHEN 'Downloaders' THEN '下载器' ELSE '媒体服务器' END, item->>'name', item->'config'->>'host'
FROM systemconfig, json_array_elements(value::json) AS item
WHERE key IN ('Downloaders', 'MediaServers') AND (item->>'enabled')::boolean AND item->'config'->>'host' <> '';
