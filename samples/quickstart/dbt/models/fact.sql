select s.id, s.category, s.cents
from {{ source('raw','sales').identifier }} s
{% if flags.WHICH == 'run' and not flags.FULL_REFRESH %}
where s.id in ({{ var('ids') | map('int') | unique | join(',') }})
{% endif %}
