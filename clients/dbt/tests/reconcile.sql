select coalesce(s.id,m.id) as id
from {{ source('raw','sales').identifier }} s
left join {{ source('raw','refunds').identifier }} r on s.id=r.id
full outer join {{ ref('net_sales').identifier }} m on m.id=s.id
where s.id is null or m.id is null or s.amount is null or m.net is null
   or s.amount - coalesce(r.amount,0) <> m.net
