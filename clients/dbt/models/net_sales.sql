select s.id, s.amount - coalesce(r.amount, 0) as net
from {{ source('raw','sales').identifier }} s
left join {{ source('raw','refunds').identifier }} r on s.id = r.id
