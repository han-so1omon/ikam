# E501: lucene, split, drop and context together.
search.bm25.k1 = 1.2
search.bm25.b = 0.75
search.terms.split = [letter-digit]
search.query.drop = file:local:question-words.txt
search.rows.context = file:local:doc-context.tsv
