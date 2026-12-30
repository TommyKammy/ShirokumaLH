select category from {{ ref('by_category').identifier }}
where category is null or n is null or n < 1 or priced is null or priced < 0 or priced > n
   or (priced = 0 and total is not null) or (priced > 0 and total is null)
