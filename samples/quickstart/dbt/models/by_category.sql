select f.category, cast(count(f.id) as bigint) as n,
       cast(count(f.cents) as bigint) as priced,
       cast(sum(f.cents) as bigint) as total
from {{ ref('fact').identifier }} f
{% if flags.WHICH == 'run' and not flags.FULL_REFRESH %}
where f.category in ({{ var('categories') | map('int') | unique | join(',') }})
{% endif %}
group by f.category
