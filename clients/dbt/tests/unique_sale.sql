select id from {{ ref('net_sales').identifier }}
group by id having count(*) > 1
