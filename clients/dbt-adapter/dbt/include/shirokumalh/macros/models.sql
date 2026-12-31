{% materialization incremental, adapter='shirokumalh' %}
  {% set key = config.require('unique_key') %}
  {% set fields = config.require('value_columns') %}
  {% set changes = var(config.require('change_var'), []) %}
  {% set existing = load_relation(this) %}
  {% if existing is none or should_full_refresh() %}
    {% call statement('reset', auto_begin=false) %}
       drop table if exists {{ this.identifier }}
    {% endcall %}
  {% endif %}
  {% call statement('main', auto_begin=false) %}

    {% if existing is none or should_full_refresh() %}
      create table {{ this.identifier }} as {{ sql }}
    {% else %}
      {% if not changes %}{{ exceptions.raise_compiler_error('Missing change keys') }}{% endif %}
      {% for value in changes %}
        {% if value is boolean or value is not integer %}{{ exceptions.raise_compiler_error('Expected integer changes') }}{% endif %}
      {% endfor %}
      merge into {{ this.identifier }} t using (
        select k.changed_key, m.* from (
          {% for value in changes | unique %}
            select cast({{ value }} as bigint) as changed_key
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
  {{ return({'relations':[this.incorporate(type='table')]}) }}
{% endmaterialization %}
