{% materialization seed, adapter='shirokumalh' %}
  {% set data = load_agate_table() %}
  {% do store_result('agate_table', response='OK', agate_table=data) %}
  {% if not data.rows or data.rows | length > 250 %}
    {{ exceptions.raise_compiler_error('Expected 1 to 250 seed rows') }}
  {% endif %}
  {% set values_sql %}
    select * from (values
      {% for row in data.rows %}
        ({% for value in row %}
          {% if value is none %} NULL
          {% elif value is string %} '{{ value | replace("'", "''") }}'
          {% elif value is number and value is not boolean and value == value | int %} {{ value | int }}
          {% else %} {{ exceptions.raise_compiler_error('Only integer and text seeds are supported') }}
          {% endif %}{% if not loop.last %},{% endif %}
        {% endfor %}){% if not loop.last %},{% endif %}
      {% endfor %}
    ) t({% for name in data.column_names %}{{ adapter.quote(name | upper) }}{% if not loop.last %},{% endif %}{% endfor %})
  {% endset %}
  {% call statement('reset', auto_begin=false) %}drop table if exists {{ this }}{% endcall %}
  {% call statement('main', auto_begin=false) %}create table {{ this }} as {{ values_sql }}{% endcall %}
  {{ return({'relations':[this.incorporate(type='table')]}) }}
{% endmaterialization %}

{% materialization table, adapter='shirokumalh' %}
  {% call statement('reset', auto_begin=false) %}drop table if exists {{ this }}{% endcall %}
  {% call statement('main', auto_begin=false) %}create table {{ this }} as {{ sql }}{% endcall %}
  {{ return({'relations':[this.incorporate(type='table')]}) }}
{% endmaterialization %}

{% materialization view, adapter='shirokumalh' %}
  {% call statement('main', auto_begin=false) %}create or replace view {{ this }} as {{ sql }}{% endcall %}
  {{ return({'relations':[this.incorporate(type='view')]}) }}
{% endmaterialization %}
