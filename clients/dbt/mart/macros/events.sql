{% macro adjustments() %}
  select event_id, seq, sold_month, category, kind, amount
  from (
    select event_id, seq, sold_month, category, kind, amount,
      row_number() over(partition by event_id order by seq) as occurrence
    from {{ source('raw','event_files' if var('files',false) else 'sale_events').identifier }}
    where seq <= {{ var('high') | int }}
  ) e where occurrence=1
{% endmacro %}

{% macro sales_ledger() %}
  {% if var('files',false) %}
  select sold_month,category,lines as line_delta,net_sales from {{ source('raw','base_months').identifier }}
  {% else %}
  select sold_month,category,1 as line_delta,net_sales from {{ source('raw','mart_sales').identifier }}
  {% endif %}
  {% if var('events',false) %}
  union all
  select sold_month,category,
         case kind when 'CANCEL' then -1 when 'SALE' then 1 else 0 end,
         case when kind='SALE' then amount else -amount end
  from ({{ adjustments() }}) e
  {% endif %}
{% endmacro %}
