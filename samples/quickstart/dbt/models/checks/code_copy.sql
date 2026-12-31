{{ config(materialized='table') }}
select code,label from {{ ref('code_view') }}
