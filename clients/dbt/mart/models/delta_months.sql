{{ config(materialized='changed') }}
select k.sold_month, k.category, c.code, count(f.id) as lines,
       coalesce(sum(f.net_sales),0) as net_sales
from (select distinct sold_month, category from {{ source('raw','changed_groups').identifier }}
      where seq > {{ var('low') | int }} and seq <= {{ var('high') | int }}) k
join {{ ref('category_map').identifier }} c on k.category=c.category
left join {{ source('raw','mart_sales').identifier }} f
  on f.sold_month=k.sold_month and f.category=k.category
group by k.sold_month,k.category,c.code
