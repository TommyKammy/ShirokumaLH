{{ config(enabled=var('events', false)) }}
-- Event IDs are immutable. Identical retries are valid, conflicting payloads are not.
select event_id as bad_id from {{ source('raw','sale_events').identifier }}
where seq <= {{ var('high') | int }}
group by event_id
having min(customer_id)<>max(customer_id) or min(sold_month)<>max(sold_month)
    or min(category)<>max(category) or min(kind)<>max(kind) or min(amount)<>max(amount)
union all
select customer_id as bad_id from {{ source('raw','customer_changes').identifier }}
where seq <= {{ var('high') | int }}
group by customer_id,valid_from,seq having min(segment)<>max(segment)
union all
select event_id as bad_id from {{ source('raw','sale_events').identifier }}
where seq is null or (seq <= {{ var('high') | int }} and
  (event_id is null or customer_id is null or sold_month is null or category is null
   or kind is null or kind not in ('RETURN','CANCEL','SALE') or amount is null or amount<=0))
union all
select customer_id as bad_id from {{ source('raw','customer_changes').identifier }}
where seq is null or (seq <= {{ var('high') | int }} and
  (customer_id is null or valid_from is null or segment is null))
