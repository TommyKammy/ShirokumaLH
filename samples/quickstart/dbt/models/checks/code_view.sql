{{ config(materialized='view') }}
select code,label from {{ ref('demo_codes') }}
