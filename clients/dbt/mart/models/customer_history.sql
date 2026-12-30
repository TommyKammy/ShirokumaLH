{{ config(enabled=var('events',false), materialized='changed') }}
{% set incremental = not var('initial', false) %}
with ranked as (
  select customer_id, valid_from, segment,
    row_number() over(partition by customer_id,valid_from order by seq desc) as version_no
  from {{ source('raw','customer_changes').identifier }}
  where seq <= {{ var('high') | int }}
  {% if incremental %}
  and customer_id in (select customer_id from {{ source('raw','customer_changes').identifier }}
      where seq > {{ var('low') | int }} and seq <= {{ var('high') | int }})
  {% endif %}
), ordered as (
  select customer_id, valid_from, segment,
    lag(segment) over(partition by customer_id order by valid_from) as previous_segment
  from ranked where version_no=1
), intervals as (
select customer_id, segment, valid_from,
  lead(valid_from) over(partition by customer_id order by valid_from) as valid_to
from ordered where previous_segment is null or previous_segment<>segment
)
{% if incremental %}
-- Every effective date remains in the append-only change log. A removed
-- boundary is a tombstone when consecutive segments become identical.
select o.customer_id, i.segment, o.valid_from, i.valid_to
from ordered o left join intervals i on o.customer_id=i.customer_id and o.valid_from=i.valid_from
{% else %}
select customer_id,segment,valid_from,valid_to from intervals
{% endif %}
