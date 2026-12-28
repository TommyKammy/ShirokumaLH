{% materialization lh_merge, adapter='duckdb' %}
  {% call statement('main', auto_begin=false) %}
    /*lh*/
    {% if var('initial', false) %}
      create table {{ this.identifier }} as {{ sql }}
    {% else %}
      merge into {{ this.identifier }} t using ({{ sql }}) s on t.id = s.id
      when matched then update set net = s.net
      when not matched then insert (id,net) values (s.id,s.net)
    {% endif %}
  {% endcall %}
  {{ return({'relations':[this]}) }}
{% endmaterialization %}
