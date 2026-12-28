{{ config(materialized='changed') }}
select d.sold_month,d.category,d.code,d.lines,d.net_sales
from {{ ref('delta_months').identifier }} d
