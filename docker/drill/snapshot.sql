-- 副本库的快照：每张表的行数与内容摘要。只输出表名、数字和摘要，不输出内容。
-- 摘要与行的先后无关；两次快照的摘要相同，表里的内容就相同。
\set ON_ERROR_STOP 1
\pset format unaligned
\pset tuples_only on
\pset fieldsep ' '
SELECT '库版本', string_agg(version_num, ',') FROM alembic_version;
SELECT '库大小', pg_database_size(current_database()) / 1048576 || ' MB';
SELECT '表', c.relname, (xpath('//n/text()', x))[1], coalesce(left((xpath('//h/text()', x))[1]::text, 12), '-')
FROM pg_class c
CROSS JOIN LATERAL query_to_xml(format(
    'SELECT count(*) AS n, md5(string_agg(md5(t::text), '''' ORDER BY md5(t::text))) AS h FROM public.%I t', c.relname), false, true, '') AS x
WHERE c.relnamespace = 'public'::regnamespace AND c.relkind = 'r'
ORDER BY c.relname;
