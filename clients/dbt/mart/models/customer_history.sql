{{ config(enabled=var('events',false), materialized='changed') }}
{% set incremental = not var('initial', false) %}
with ranked as (
  select src.customer_id, src.valid_from, src.segment,
    row_number() over(partition by src.customer_id,src.valid_from order by src.seq desc) as version_no
  from {{ source('raw','customer_changes').identifier }} src
  where src.seq <= {{ var('high') | int }}
  {% if incremental %}
  and src.customer_id in (select changed.customer_id from {{ source('raw','customer_changes').identifier }} changed
      where changed.seq > {{ var('low') | int }} and changed.seq <= {{ var('high') | int }})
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
