{% materialization seed, adapter='duckdb' %}
  {% set data = load_agate_table() %}
  {% do store_result('agate_table', response='OK', agate_table=data) %}
  {% call statement('main', auto_begin=false) %}
    /*lh*/ create table category_map as select category, code from (values
    {% for row in data.rows %}
      ('{{ row[0] | replace("'", "''") }}', {{ row[1] | int }}){% if not loop.last %},{% endif %}
    {% endfor %}
    ) t(category,code)
  {% endcall %}
  {{ return({'relations':[this]}) }}
{% endmaterialization %}

{% materialization changed, adapter='duckdb' %}
  {% call statement('main', auto_begin=false) %}
    /*lh*/
    {% if var('initial', false) %}
      create table {{ this.identifier }} as
      {% if this.identifier == 'monthly' %}
        select * from ({{ sql }}) s where s.lines > 0
      {% else %}
        {{ sql }}
      {% endif %}
    {% elif this.identifier == 'customer_history' %}
      insert overwrite into customer_history {{ sql }}
    {% elif this.identifier == 'delta_months' %}
      insert overwrite into delta_months {{ sql }}
    {% else %}
      merge into monthly t using ({{ sql }}) s
      on t.sold_month=s.sold_month and t.category=s.category
      when matched and s.lines=0 then delete
      when matched and (s.lines<>t.lines or s.net_sales<>t.net_sales or s.code<>t.code)
        then update set lines=s.lines, net_sales=s.net_sales, code=s.code
      when not matched and s.lines>0 then insert (sold_month,category,code,lines,net_sales)
        values(s.sold_month,s.category,s.code,s.lines,s.net_sales)
    {% endif %}
  {% endcall %}
  {{ return({'relations':[this]}) }}
{% endmaterialization %}
