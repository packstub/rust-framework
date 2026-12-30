use laravel::Application;
use laravel::config::Env;
use laravel::foundation::ApplicationBuilder;
use laravel::http::{HeaderValue, Method, Next, Request, Response, middleware};
use laravel::routing::{Action, Resource, Router, resource};
use laravel::testing::{MakesConsoleRequests, MakesHttpRequests};

mod photos {
    use laravel::routing::Params;

    pub async fn index() -> &'static str {
        "photos.index"
    }
    pub async fn create() -> &'static str {
        "photos.create"
    }
    pub async fn store() -> &'static str {
        "photos.store"
    }
    pub async fn show(Params(photo): Params<u64>) -> String {
        format!("photos.show {photo}")
    }
    pub async fn edit(Params(photo): Params<u64>) -> String {
        format!("photos.edit {photo}")
    }
    pub async fn update(Params(photo): Params<u64>) -> String {
        format!("photos.update {photo}")
    }
    pub async fn destroy(Params(photo): Params<u64>) -> String {
        format!("photos.destroy {photo}")
    }
    pub async fn publish() -> &'static str {
        "photos.publish"
    }

    pub mod comments {
        use laravel::routing::Params;

        pub async fn index(Params(photo): Params<u64>) -> String {
            format!("comments.index {photo}")
        }
        pub async fn store(Params(photo): Params<u64>) -> String {
            format!("comments.store {photo}")
        }
        pub async fn show(Params(params): Params<Vec<u64>>) -> String {
            format!("comments.show {params:?}")
        }
        pub async fn destroy(Params(params): Params<Vec<u64>>) -> String {
            format!("comments.destroy {params:?}")
        }
    }
}

mod http {
    pub mod handlers {
        pub mod blog_posts {
            use laravel::routing::Params;

            pub async fn show(Params(post): Params<u64>) -> String {
                format!("blog_posts.show {post}")
            }
        }
    }
}

use photos as albums;
use photos as drafts;

mod profile {
    pub async fn index() {}
    pub async fn create() -> &'static str {
        "profile.create"
    }
    pub async fn store() -> &'static str {
        "profile.store"
    }
    pub async fn show() -> &'static str {
        "profile.show"
    }
    pub async fn edit() -> &'static str {
        "profile.edit"
    }
    pub async fn update() -> &'static str {
        "profile.update"
    }
    pub async fn destroy() -> &'static str {
        "profile.destroy"
    }
}

#[middleware]
async fn tag_audited(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert("x-audited", HeaderValue::from_static("yes"));
    response
}

#[middleware]
async fn tag_group(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert("x-group", HeaderValue::from_static("yes"));
    response
}

fn configure(routes: impl FnOnce(&mut Router) + 'static) -> ApplicationBuilder {
    Application::configure()
        .replace_env(Env::default())
        .with_routing(|routing, _| {
            routing.routes(routes);
        })
}

#[tokio::test]
async fn every_action_gets_its_conventional_route() {
    use http::handlers::blog_posts as r#type;
    let app = configure(|route| {
        resource!(photos);
        resource!(http::handlers::blog_posts);
        resource!(r#type::{show});
        route.post("/publish", photos::publish);
    })
    .create();

    for (method, uri, expected) in [
        (Method::GET, "/photos", "photos.index"),
        (Method::GET, "/photos/create", "photos.create"),
        (Method::POST, "/photos", "photos.store"),
        (Method::GET, "/photos/7", "photos.show 7"),
        (Method::GET, "/photos/7/edit", "photos.edit 7"),
        (Method::PUT, "/photos/7", "photos.update 7"),
        (Method::PATCH, "/photos/7", "photos.update 7"),
        (Method::DELETE, "/photos/7", "photos.destroy 7"),
    ] {
        app.request(method.clone(), uri).await.assert_ok().assert_see(expected);
    }
    app.post("/photos/7/publish").await.assert_not_found();
    app.get("/type/3").await.assert_ok().assert_see("blog_posts.show 3");
    app.get("/blog-posts/3")
        .await
        .assert_ok()
        .assert_see("blog_posts.show 3");

    app.scope(async || {
        assert_eq!(
            laravel::url::route(photos::show, 7).unwrap(),
            "http://localhost/photos/7"
        );
        assert_eq!(
            laravel::url::route(photos::edit, 7).unwrap(),
            "http://localhost/photos/7/edit"
        );
    })
    .await;
}

#[tokio::test]
async fn a_resource_has_only_the_actions_it_lists() {
    let app = configure(|route| {
        resource!(photos::{index, show});
        resource!(albums).except([Action::Show, Action::Edit]);
    })
    .create();

    app.get("/albums").await.assert_ok();
    app.delete("/albums/7").await.assert_ok();
    app.get("/albums/7").await.assert_method_not_allowed();
    app.get("/albums/7/edit").await.assert_not_found();
    app.get("/albums/create").await.assert_ok().assert_see("photos.create");
    app.get("/photos").await.assert_ok();
    app.get("/photos/7").await.assert_ok();
    app.post("/photos").await.assert_method_not_allowed();
    app.delete("/photos/7").await.assert_method_not_allowed();
    app.get("/photos/7/edit").await.assert_not_found();
}

#[tokio::test]
async fn nested_resources_name_their_parents_unless_shallow() {
    let app = configure(|route| {
        resource!(photos::comments::{index, show});
        route.prefix("/shallow").group(|route| {
            resource!(photos::comments::{store, destroy}).shallow();
        });
    })
    .create();

    app.get("/photos/3/comments")
        .await
        .assert_ok()
        .assert_see("comments.index 3");
    app.get("/photos/3/comments/9")
        .await
        .assert_ok()
        .assert_see("comments.show [3, 9]");
    app.post("/shallow/photos/3/comments")
        .await
        .assert_ok()
        .assert_see("comments.store 3");
    app.delete("/shallow/comments/9")
        .await
        .assert_ok()
        .assert_see("comments.destroy [9]");
}

#[tokio::test]
async fn single_resources_have_no_parameter_and_the_actions_they_list() {
    let app = configure(|route| {
        resource!(profile::{show, edit, update}).single();
        resource!(profile::{create, store, show, destroy})
            .name("photos.thumbnail")
            .single();
    })
    .create();

    app.get("/profile").await.assert_ok().assert_see("profile.show");
    app.get("/profile/edit").await.assert_ok().assert_see("profile.edit");
    app.put("/profile").await.assert_ok().assert_see("profile.update");
    app.delete("/profile").await.assert_method_not_allowed();

    app.get("/photos/3/thumbnail/create")
        .await
        .assert_ok()
        .assert_see("profile.create");
    app.post("/photos/3/thumbnail")
        .await
        .assert_ok()
        .assert_see("profile.store");
    app.delete("/photos/3/thumbnail")
        .await
        .assert_ok()
        .assert_see("profile.destroy");
}

#[tokio::test]
async fn parameters_can_be_renamed() {
    let app = configure(|route| {
        route.prefix("/admin").group(|route| {
            resource!(photos::{index, show}).parameters([("photos", "admin_photo")]);
        });
    })
    .create();

    app.get("/admin/photos/5").await.assert_ok().assert_see("photos.show 5");
    let result = app.command("route:list --json").await;
    result.assert_successful();
    let routes: serde_json::Value = serde_json::from_str(result.output()).unwrap();
    let uris: Vec<&str> = routes
        .as_array()
        .unwrap()
        .iter()
        .map(|route| route["uri"].as_str().unwrap())
        .collect();
    assert!(uris.contains(&"/admin/photos/{admin_photo}"), "{uris:?}");
    assert!(uris.contains(&"/admin/photos"), "{uris:?}");
}

#[tokio::test]
async fn middleware_applies_to_every_action_or_some() {
    let app = configure(|route| {
        route.middleware(tag_group).group(|route| {
            resource!(photos::{index, store, show, destroy})
                .middleware_for([Action::Store, Action::Destroy], tag_audited)
                .without_middleware_for::<tag_group>(Action::Index);
        });
        resource!(albums::{show}).middleware(tag_audited);
        route.middleware(tag_group).group(|route| {
            resource!(drafts::{index}).without_middleware::<tag_group>();
        });
    })
    .create();

    app.post("/photos")
        .await
        .assert_header("x-audited", "yes")
        .assert_header("x-group", "yes");
    app.delete("/photos/1").await.assert_header("x-audited", "yes");
    app.get("/photos/1")
        .await
        .assert_header_missing("x-audited")
        .assert_header("x-group", "yes");
    app.get("/photos").await.assert_header_missing("x-group");
    app.get("/albums/1").await.assert_header("x-audited", "yes");
    app.get("/drafts").await.assert_header_missing("x-group");
}

#[test]
fn definitions_that_cant_work_stop_the_application() {
    let error = configure(|route| {
        resource!(profile).single();
        resource!(photos::comments).name("photos..comments");
    })
    .try_create()
    .unwrap_err()
    .to_string();

    assert!(
        error.contains("the single resource `profile` can't have an `index` action"),
        "{error}"
    );
    assert!(error.contains("`photos..comments` isn't a resource name"), "{error}");
}

#[tokio::test]
async fn resource_parameters_keep_the_final_e_in_cache() {
    let app = configure(|route| {
        route.resource("caches", Resource::new().show(photos::show));
    })
    .create();

    app.scope(async || {
        assert_eq!(
            laravel::url::route(photos::show, [("cache", "3")]).unwrap(),
            "http://localhost/caches/3"
        );
    })
    .await;
}

#[tokio::test]
async fn parameters_can_be_renamed_by_the_modules_spelling() {
    let app = configure(|route| {
        resource!(http::handlers::blog_posts).parameters([("blog_posts", "post")]);
    })
    .create();

    app.get("/blog-posts/3").await.assert_see("blog_posts.show 3");
    app.scope(async || {
        assert_eq!(
            laravel::url::route(http::handlers::blog_posts::show, [("post", "3")]).unwrap(),
            "http://localhost/blog-posts/3"
        );
    })
    .await;
}

#[tokio::test]
async fn parameters_of_underscored_names_can_be_renamed_by_either_spelling() {
    let app = configure(|route| {
        route
            .resource("blog_posts", Resource::new().show(http::handlers::blog_posts::show))
            .parameters([("blog_posts", "post")]);
        route
            .resource("draft_posts", Resource::new().show(photos::show))
            .parameters([("draft-posts", "draft")]);
    })
    .create();

    app.scope(async || {
        assert_eq!(
            laravel::url::route(http::handlers::blog_posts::show, [("post", "3")]).unwrap(),
            "http://localhost/blog_posts/3"
        );
        assert_eq!(
            laravel::url::route(photos::show, [("draft", "4")]).unwrap(),
            "http://localhost/draft_posts/4"
        );
    })
    .await;
}

#[test]
fn renaming_a_parameter_the_resource_doesnt_have_stops_the_application() {
    let error = configure(|route| {
        resource!(photos::comments).parameters([("photo", "album")]);
    })
    .try_create()
    .unwrap_err()
    .to_string();

    assert!(
        error.contains("`photo` isn't a segment of the resource `photos.comments`"),
        "{error}"
    );
}
