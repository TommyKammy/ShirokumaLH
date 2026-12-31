{{ config(unique_key='id', value_columns=['category', 'cents'], change_var='ids') }}
select s.id, s.category, s.cents
from {{ source('raw','sales').identifier }} s
{% if is_incremental() %}
where s.id in ({{ var('ids', []) | map('int') | unique | join(',') or 'NULL' }})
{% endif %}
