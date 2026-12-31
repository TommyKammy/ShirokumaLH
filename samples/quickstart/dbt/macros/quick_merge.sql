{% materialization quick_merge, adapter='duckdb' %}
  {% set detail = model.name == 'fact' %}
  {% set key = 'id' if detail else 'category' %}
  {% set fields = ['category','cents'] if detail else ['n','priced','total'] %}
  {% if flags.FULL_REFRESH %}
    {% call statement('reset', auto_begin=false) %}
      /*lh*/ drop table if exists {{ this.identifier }}
    {% endcall %}
  {% endif %}
  {% call statement('main', auto_begin=false) %}
    /*lh*/
    {% if flags.FULL_REFRESH %}
      create table {{ this.identifier }} as {{ sql }}
    {% else %}
      merge into {{ this.identifier }} t using (
        select k.changed_key, m.* from (
          {% for value in var('ids' if detail else 'categories') | map('int') | unique %}
            select cast({{ value | int }} as bigint) as changed_key
            {% if not loop.last %} union all {% endif %}
          {% endfor %}
        ) k left join ({{ sql }}) m on k.changed_key=m.{{ key }}
      ) s on t.{{ key }}=s.changed_key
      when matched and s.{{ key }} is null then delete
      when matched then update set
        {% for field in fields %} {{ field }}=s.{{ field }}{% if not loop.last %},{% endif %}{% endfor %}
      when not matched and s.{{ key }} is not null then insert ({{ key }},{{ fields | join(',') }})
        values (s.{{ key }},s.{{ fields | join(',s.') }})
    {% endif %}
  {% endcall %}
  {{ return({'relations':[this]}) }}
{% endmaterialization %}
