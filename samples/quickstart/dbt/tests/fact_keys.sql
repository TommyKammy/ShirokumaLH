select id from {{ ref('fact').identifier }}
group by id having id is null or count(*) <> 1 or count(category) <> 1
