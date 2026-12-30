{{ config(materialized='changed') }}
select k.sold_month, k.category, c.code, {{ 'coalesce(sum(f.line_delta),0)' if var('events',false) else 'count(f.id)' }} as lines,
       coalesce(sum(f.net_sales),0) as net_sales
from (
      {% if var('events',false) %}
      {% if var('initial',false) %}
      select distinct sold_month,category from {{ source('raw','mart_sales').identifier }}
      union
      {% endif %}
      select distinct sold_month,category from ({{ adjustments() }}) a
      where seq > {{ var('low') | int }}
      {% else %}
      select distinct sold_month, category from {{ source('raw','changed_groups').identifier }}
      where seq > {{ var('low') | int }} and seq <= {{ var('high') | int }}
      {% endif %}) k
join {{ ref('category_map').identifier }} c on k.category=c.category
left join {% if var('events',false) %}({{ sales_ledger() }}){% else %}{{ source('raw','mart_sales').identifier }}{% endif %} f
  on f.sold_month=k.sold_month and f.category=k.category
group by k.sold_month,k.category,c.code
