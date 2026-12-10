use ensaio::cli::pick_scenario;
use ensaio::{EnsaioSpec, load_all};

const TWO: &str = r#"
(defensaio :name "first" :scope "trial" :ttl "5m" :claim "a" :systems ()
  :assertions ((:id "x" :kind CustomJob :target "t")))
(defensaio :name "second" :scope "trial" :ttl "5m" :claim "b" :systems ()
  :assertions ((:id "y" :kind CustomJob :target "t")))
"#;

fn specs() -> Vec<EnsaioSpec> {
    load_all::<EnsaioSpec>(TWO).unwrap()
}

#[test]
fn no_name_runs_the_first_scenario() {
    assert_eq!(pick_scenario(specs(), None).unwrap().name, "first");
}

#[test]
fn a_name_runs_that_scenario_not_the_first() {
    assert_eq!(
        pick_scenario(specs(), Some("second")).unwrap().name,
        "second"
    );
}

#[test]
fn an_unknown_name_is_refused_with_the_names_there_are() {
    let e = pick_scenario(specs(), Some("third")).unwrap_err();
    assert_eq!(e, "no scenario third; scenarios: first, second");
}

#[test]
fn an_empty_file_is_refused() {
    assert_eq!(pick_scenario(Vec::new(), None).unwrap_err(), "no scenario");
}
