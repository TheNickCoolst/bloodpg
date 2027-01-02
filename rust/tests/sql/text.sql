-- Texts: characters instead of bytes, patterns, and the functions around them.
select length('Äö€😀'), char_length('abc'), octet_length('Äö€😀'), bit_length('a'), length('');
= 4|3|11|8|0
select upper('straße äö'), lower('ÄÖ ABC'), initcap('hello wORLD foo-bar');
= STRAßE ÄÖ|äö abc|Hello World Foo-Bar
select substr('Äbcdef', 2, 3), substr('abc', 0), substr('abc', -1, 3), substring('abcdef' from 2 for 2), substring('abcdef' from 3), substring('abcdef' for 2);
= bcd|abc|a|bc|cdef|ab
select substr('abc', 2, -1);
! 22011
select left('abcde', 2), left('abcde', -2), right('abcde', 2), right('abcde', -2), left('€uro', 1), left('a', 0);
= ab|abc|de|cde|€|
select position('c' in 'abcd'), strpos('Äbc', 'c'), strpos('abc', 'x'), strpos('abc', '');
= 3|3|0|1
select trim('  a b  '), ltrim('xxaxx', 'x'), rtrim('xxaxx', 'x'), btrim('xyaxy', 'yx'), trim(both 'x' from 'xax'), trim(leading from '  a'), trim(trailing 'b' from 'abb');
= a b|axx|xxa|a|a|a|a
select lpad('7', 3, '0'), rpad('ab', 5, 'xy'), lpad('abcdef', 3), rpad('a', 0), lpad('a', 4, '');
= 007|abxyx|abc||a
select concat('a', null, 1, true), concat_ws(', ', 'a', null, 'b'), concat_ws(null, 'a', 'b'), 'a' || null, 'a' || 1 || 2.50;
= a1t|a, b|~|~|a12.50
select split_part('a,b,c', ',', 2), split_part('a,b,c', ',', 9), split_part('a,b,c', ',', -1), split_part('abc', '', 1);
= b||c|abc
select split_part('a', ',', 0);
! 22023
select ascii('€'), chr(8364), ascii(''), chr(65);
= 8364|€|0|A
select chr(0);
! 54000
select 'abc' like 'a%', 'abc' like '_b_', 'abc' like 'b', 'a%c' like 'a\%c', 'aXc' like 'a\%c', 'ABC' ilike 'a%', 'abc' not like 'x%', null like 'a';
= t|t|f|t|f|t|t|~
select 'abc' ~ '^a.c$', 'abc' ~ 'B', 'abc' ~* 'B', 'abc' !~ 'x', 'foo123' ~ '\d+$', 'a.b' ~ 'a\.b', 'tab' ~ '[[:alpha:]]{3}';
= t|f|t|t|t|t|t
select 'a' ~ '(';
! 2201B
select 'a' < 'b', 'B' < 'a', 'abc' < 'abd', 'a' < 'aa', '' < 'a', 'Z' < 'Ä';
= t|t|t|t|t|t
-- differs: char(n) comes back without the blanks at its end.
select 'a'::varchar(3), 'abcdef'::varchar(3), 'ab'::char(4), 'ab'::char(4) = 'ab', length('ab'::char(4)), 'abc'::char;
= a|abc|ab|t|2|a
select 'x'::text collate "C";
= x
select E'a\tb\nc', E'\\', E'\u00e4', E'it\'s', 'a\nb', $$dollar 'quoted'$$, $tag$a $$ b $$ c$tag$;
= a	b\nc|\\|ä|it's|a\\nb|dollar 'quoted'|a $$ b $$ c
select string_agg(x, ',') from (select x from (values ('b'), ('a'), (null)) v(x) order by x) q;
= a,b
select 'abc' = 'abc ', 'a' = 'A', 'a' <> 'b';
= f|f|t
select '\xDEADbeef'::bytea, '\x'::bytea, length('\x0102'::bytea), 'abc'::bytea, '\x01'::bytea < '\x02'::bytea, '\x0102'::bytea || '\x03'::bytea;
= \\xdeadbeef|\\x|2|\\x616263|t|\\x010203
select '\x0'::bytea;
! 22023
select 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'::uuid, 'A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11'::uuid = 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'::uuid;
= a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11|t
select 'no uuid'::uuid;
! 22P02
create table names(id int primary key, n text, v varchar(5), c char(3));
+ CREATE TABLE
insert into names values (1, 'Zoë', 'abc', 'a'), (2, 'zoe', 'ABC', 'b  '), (3, null, null, null), (4, '', '', ''), (5, 'Äpfel', 'äöü€ß', 'ab');
+ INSERT 0 5
insert into names values (6, 'x', 'toolong', 'a');
! 22001
insert into names values (7, 'x', 'four  ', 'abcd');
! 22001
insert into names values (8, 'x', 'five     ', 'abc   ');
+ INSERT 0 1
-- differs: char(n) comes back without the blanks at its end.
select id, n, v, c, length(c), length(v) from names order by n, id;
= 4||||0|0
= 1|Zoë|abc|a|1|3
= 8|x|five |abc|3|5
= 2|zoe|ABC|b|1|3
= 5|Äpfel|äöü€ß|ab|2|5
= 3|~|~|~|~|~
-- reopen
select id from names where c = 'a' or c = 'b' order by id;
= 1
= 2
select id, v || '|', c || '|' from names order by id;
= 1|abc\||a\|
= 2|ABC\||b\|
= 3|~|~
= 4|\||\|
= 5|äöü€ß\||ab\|
= 8|five \||abc\|
select id from names where n like '%e' or n ilike 'ä%' order by id;
= 2
= 5
select max(n), min(n), max(v), count(n), count(distinct lower(n)) from names;
= Äpfel||äöü€ß|5|5
select upper(n) u, count(*) from names group by upper(n) order by u nulls first;
= ~|1
= |1
= X|1
= ZOE|1
= ZOË|1
= ÄPFEL|1
select md5('abc'), repeat('ab', 3), repeat('x', -1), replace('banana', 'an', 'x'), replace('abc', '', 'x');
= 900150983cd24fb0d6963f7d28e17f72|ababab||bxxa|abc
select 'Äpfel' like 'Ä_fel', 'a€b' like 'a_b', 'line1' || chr(10) || 'line2' like 'line1%', '' like '', '' like '%';
= t|t|t|t|t
select string_agg(x, ',') from (values ('b')) v(x);
= b
