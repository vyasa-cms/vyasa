-- A WordPress 6.x database as pgloader loads it with its default casts:
-- identifiers lower-cased (ID -> id), `bigint(20) unsigned` -> numeric,
-- `datetime` -> timestamptz with zero dates as NULL, longtext/varchar -> text.
-- Only the tables and columns the importer reads, plus a few it must ignore.
CREATE TABLE wp_users (
    id numeric PRIMARY KEY, user_login text NOT NULL, user_pass text NOT NULL,
    user_nicename text NOT NULL, user_email text NOT NULL, user_registered timestamptz,
    display_name text NOT NULL
);
CREATE TABLE wp_posts (
    id numeric PRIMARY KEY, post_author numeric NOT NULL, post_date timestamptz,
    post_date_gmt timestamptz, post_content text NOT NULL, post_title text NOT NULL,
    post_excerpt text NOT NULL, post_status text NOT NULL, comment_status text NOT NULL,
    post_name text NOT NULL, post_modified_gmt timestamptz, post_parent numeric NOT NULL,
    guid text NOT NULL, menu_order bigint NOT NULL, post_type text NOT NULL,
    post_mime_type text NOT NULL, comment_count bigint NOT NULL
);
CREATE TABLE wp_options (
    option_id numeric PRIMARY KEY, option_name text NOT NULL, option_value text NOT NULL
);
CREATE TABLE wp_postmeta (
    meta_id numeric PRIMARY KEY, post_id numeric NOT NULL, meta_key text, meta_value text
);
CREATE TABLE wp_terms (
    term_id numeric PRIMARY KEY, name text NOT NULL, slug text NOT NULL, term_group bigint NOT NULL
);
CREATE TABLE wp_term_taxonomy (
    term_taxonomy_id numeric PRIMARY KEY, term_id numeric NOT NULL, taxonomy text NOT NULL,
    description text NOT NULL, parent numeric NOT NULL, count bigint NOT NULL
);
CREATE TABLE wp_term_relationships (
    object_id numeric NOT NULL, term_taxonomy_id numeric NOT NULL, term_order bigint NOT NULL,
    PRIMARY KEY (object_id, term_taxonomy_id)
);
CREATE TABLE wp_comments (
    comment_id numeric PRIMARY KEY, comment_post_id numeric NOT NULL, comment_author text NOT NULL,
    comment_author_email text NOT NULL, comment_author_url text NOT NULL,
    comment_date timestamptz, comment_date_gmt timestamptz, comment_content text NOT NULL,
    comment_approved text NOT NULL, comment_type text NOT NULL, comment_parent numeric NOT NULL,
    user_id numeric NOT NULL
);

INSERT INTO wp_users VALUES
    (1, 'admin', '$P$Bxxxx', 'admin', 'wp-admin@example.com', '2024-01-01 00:00:00+00', 'Site Admin'),
    (7, 'alice', '$P$Byyyy', 'alice', 'alice@example.com', '2024-02-01 00:00:00+00', 'Alice Author');

-- Ids are deliberately not 1..n: a post id equal to a comment id (3) would
-- hide a reply mapped through the wrong table.
INSERT INTO wp_posts VALUES
    (3, 7, '2024-05-04 12:30:00+02', '2024-05-04 10:30:00+00', '<p>First <strong>post</strong>.</p>',
     'Hello world', 'the excerpt', 'publish', 'open', 'hello-world', '2024-05-05 00:00:00+00', 0,
     'https://old.example.com/?p=3', 0, 'post', '', 3),
    (12, 7, NULL, NULL, '<p>Not yet.</p>', 'A draft', '', 'draft', 'open', '', NULL, 0,
     'https://old.example.com/?p=12', 0, 'post', '', 0),
    (14, 1, '2023-11-20 09:00:00+00', '2023-11-20 09:00:00+00', '<p>About us.</p>', 'About', '',
     'publish', 'closed', 'about', NULL, 0, 'https://old.example.com/about/', 0, 'page', '', 0),
    (15, 1, NULL, NULL, '', 'Hello world', '', 'inherit', 'closed', '3-revision-v1', NULL, 3,
     'https://old.example.com/?p=15', 0, 'revision', '', 0),
    (20, 7, '2024-05-04 12:00:00+02', '2024-05-04 10:00:00+00', '', 'photo', '', 'inherit', 'open',
     'photo', NULL, 3, 'https://old.example.com/wp-content/uploads/2024/05/photo.jpg', 0,
     'attachment', 'image/jpeg', 0);

INSERT INTO wp_options VALUES
    (1, 'home', 'https://old.example.com'),
    (2, 'permalink_structure', '/%year%/%monthnum%/%postname%/');

INSERT INTO wp_postmeta VALUES
    (1, 20, '_wp_attached_file', '2024/05/photo.jpg'),
    (2, 20, '_wp_attachment_metadata', 'a:0:{}'),
    (3, 3, '_edit_lock', '1714818600:1');

INSERT INTO wp_terms VALUES (1, 'Uncategorized', 'uncategorized', 0), (5, 'News', 'news', 0),
    (6, 'rust', 'rust', 0), (8, 'main-menu', 'main-menu', 0);
-- term_taxonomy_id differs from term_id, as on any site that has deleted a term.
INSERT INTO wp_term_taxonomy VALUES (1, 1, 'category', '', 0, 0), (9, 5, 'category', '', 0, 1),
    (10, 6, 'post_tag', '', 0, 1), (11, 8, 'nav_menu', '', 0, 0);
INSERT INTO wp_term_relationships VALUES (3, 9, 0), (3, 10, 0), (14, 11, 0);

INSERT INTO wp_comments VALUES
    (3, 3, 'Bob', 'bob@example.com', '', '2024-05-06 08:00:00+02', '2024-05-06 06:00:00+00',
     'Nice post.', '1', 'comment', 0, 0),
    (4, 3, 'Alice Author', 'alice@example.com', '', '2024-05-06 09:00:00+02',
     '2024-05-06 07:00:00+00', 'Thanks, Bob.', '1', 'comment', 3, 7),
    (5, 3, 'spammer', 'spam@example.com', '', NULL, NULL, 'buy now', 'spam', 'comment', 0, 0),
    (6, 3, 'Carol', 'carol@example.com', '', NULL, NULL, 'awaiting moderation', '0', 'comment', 0, 0),
    (7, 3, 'Other blog', '', 'https://other.example.com/post', NULL, NULL, 'linked here', '1', 'pingback', 0, 0);
