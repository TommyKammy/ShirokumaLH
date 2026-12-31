{{ config(unique_key='category', value_columns=['n', 'priced', 'total'], change_var='categories') }}
select f.category, cast(count(f.id) as bigint) as n,
       cast(count(f.cents) as bigint) as priced,
       cast(sum(f.cents) as bigint) as total
from {{ ref('fact').identifier }} f
{% if is_incremental() %}
where f.category in ({{ var('categories', []) | map('int') | unique | join(',') or 'NULL' }})
{% endif %}
group by f.category
