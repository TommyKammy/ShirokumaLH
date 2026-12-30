{{ config(enabled=var('events',false), materialized='changed') }}
with ranked as (
  select customer_id, valid_from, segment,
    row_number() over(partition by customer_id,valid_from order by seq desc) as version_no
  from {{ source('raw','customer_changes').identifier }}
  where seq <= {{ var('high') | int }}
), ordered as (
  select customer_id, valid_from, segment,
    lag(segment) over(partition by customer_id order by valid_from) as previous_segment
  from ranked where version_no=1
)
select customer_id, segment, valid_from,
  lead(valid_from) over(partition by customer_id order by valid_from) as valid_to
from ordered where previous_segment is null or previous_segment<>segment
