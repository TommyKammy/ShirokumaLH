select id from {{ ref('net_sales').identifier }}
where id is null or net is null or net < 0
